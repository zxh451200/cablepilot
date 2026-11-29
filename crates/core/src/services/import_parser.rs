use crate::domain::import::{MAX_IMPORT_CELL_CHARS, MAX_IMPORT_COLUMNS, MAX_IMPORT_ROWS};
use crate::AppError;
use calamine::{Data, Reader, Xlsx};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::io::Cursor;

pub(crate) struct ParsedImport {
    pub headers: Vec<String>,
    pub rows: Vec<(usize, Value)>,
}

pub(crate) fn parse(file_name: &str, content: &[u8]) -> Result<ParsedImport, AppError> {
    if file_name.to_ascii_lowercase().ends_with(".csv") {
        parse_csv(content)
    } else {
        parse_xlsx(content)
    }
}

fn parse_csv(content: &[u8]) -> Result<ParsedImport, AppError> {
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(false)
        .from_reader(content);
    let headers = reader
        .records()
        .next()
        .ok_or_else(|| AppError::Validation("CSV 缺少表头".into()))?
        .map_err(|error| AppError::Validation(format!("CSV 表头无法解析：{error}")))?;
    let headers = normalize_headers(headers.iter().map(|value| value.to_string()))?;
    let mut rows = Vec::new();
    let mut byte_cursor = 0_usize;
    let mut line_cursor = 1_usize;
    for (index, record) in reader.records().enumerate() {
        if rows.len() == MAX_IMPORT_ROWS {
            return Err(AppError::Validation(format!(
                "导入数据行不能超过 {MAX_IMPORT_ROWS}"
            )));
        }
        let record = record.map_err(|error| {
            AppError::Validation(format!("CSV 第 {} 行无法解析：{error}", index + 2))
        })?;
        if record.iter().all(|value| value.trim().is_empty()) {
            continue;
        }
        let mut start = record
            .position()
            .map_or(byte_cursor, |position| position.byte() as usize)
            .min(content.len());
        while start < content.len() && matches!(content[start], b'\r' | b'\n') {
            start += 1;
        }
        line_cursor += content[byte_cursor..start]
            .iter()
            .filter(|&&byte| byte == b'\n')
            .count();
        byte_cursor = start;
        rows.push((
            line_cursor,
            row_value(&headers, record.iter().map(|value| value.to_string()))?,
        ));
    }
    Ok(ParsedImport { headers, rows })
}

const MAX_XLSX_ENTRIES: usize = 1_024;
const MAX_XLSX_UNCOMPRESSED_BYTES: u64 = 64 * 1024 * 1024;

fn parse_xlsx(content: &[u8]) -> Result<ParsedImport, AppError> {
    validate_xlsx_archive(content)?;
    let mut workbook: Xlsx<_> = calamine::open_workbook_from_rs(Cursor::new(content))
        .map_err(|error| AppError::Validation(format!("XLSX 工作簿无法打开：{error}")))?;
    let sheet = workbook
        .sheet_names()
        .first()
        .cloned()
        .ok_or_else(|| AppError::Validation("XLSX 至少需要一个工作表".into()))?;
    let range = workbook
        .worksheet_range(&sheet)
        .map_err(|error| AppError::Validation(format!("XLSX 工作表无法读取：{error}")))?;
    let mut iterator = range.rows();
    let header_row = iterator
        .next()
        .ok_or_else(|| AppError::Validation("XLSX 缺少表头".into()))?;
    let headers = normalize_headers(header_row.iter().map(cell_text))?;
    let mut rows = Vec::new();
    for (index, cells) in iterator.enumerate() {
        if rows.len() == MAX_IMPORT_ROWS {
            return Err(AppError::Validation(format!(
                "导入数据行不能超过 {MAX_IMPORT_ROWS}"
            )));
        }
        if cells.iter().all(calamine::DataType::is_empty) {
            continue;
        }
        let values: Vec<_> = cells.iter().map(cell_text).collect();
        rows.push((index + 2, row_value(&headers, values.into_iter())?));
    }
    Ok(ParsedImport { headers, rows })
}

fn validate_xlsx_archive(content: &[u8]) -> Result<(), AppError> {
    let mut archive = zip::ZipArchive::new(Cursor::new(content))
        .map_err(|error| AppError::Validation(format!("XLSX 压缩包无法打开：{error}")))?;
    if archive.len() > MAX_XLSX_ENTRIES {
        return Err(AppError::Validation("XLSX 压缩包条目过多".into()));
    }
    let mut total = 0_u64;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|error| AppError::Validation(format!("XLSX 压缩包条目无法读取：{error}")))?;
        total = total
            .checked_add(entry.size())
            .ok_or_else(|| AppError::Validation("XLSX 解压后大小超过上限".into()))?;
        if total > MAX_XLSX_UNCOMPRESSED_BYTES {
            return Err(AppError::Validation(
                "XLSX 解压后大小超过 64 MiB 上限".into(),
            ));
        }
    }
    Ok(())
}

fn normalize_headers(headers: impl Iterator<Item = String>) -> Result<Vec<String>, AppError> {
    let headers: Vec<_> = headers
        .map(|header| header.trim().trim_start_matches('\u{feff}').to_string())
        .collect();
    if headers.is_empty() || headers.len() > MAX_IMPORT_COLUMNS {
        return Err(AppError::Validation(format!(
            "导入列数必须在 1–{MAX_IMPORT_COLUMNS} 之间"
        )));
    }
    let mut unique = BTreeSet::new();
    for (index, header) in headers.iter().enumerate() {
        if header.is_empty() || header.chars().count() > 200 {
            return Err(AppError::Validation(format!(
                "第 {} 列表头不能为空且不能超过 200 字符",
                index + 1
            )));
        }
        if !unique.insert(header.as_str()) {
            return Err(AppError::Validation(format!("列表头重复：{header}")));
        }
    }
    Ok(headers)
}

fn row_value(headers: &[String], values: impl Iterator<Item = String>) -> Result<Value, AppError> {
    let mut row = Map::new();
    for (header, value) in headers.iter().zip(values) {
        let value = value.trim();
        if value.chars().count() > MAX_IMPORT_CELL_CHARS {
            return Err(AppError::Validation(format!(
                "列 {header} 的单元格不能超过 {MAX_IMPORT_CELL_CHARS} 字符"
            )));
        }
        row.insert(header.clone(), Value::String(value.to_string()));
    }
    Ok(Value::Object(row))
}

fn cell_text(cell: &Data) -> String {
    match cell {
        Data::Empty => String::new(),
        Data::String(value) | Data::DateTimeIso(value) | Data::DurationIso(value) => value.clone(),
        Data::Int(value) => value.to_string(),
        Data::Float(value) => value.to_string(),
        Data::Bool(value) => value.to_string(),
        Data::DateTime(value) => value.to_string(),
        Data::Error(value) => format!("#{value:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn csv_preserves_source_rows_and_skips_empty_records() {
        let parsed = parse(
            "skus.csv",
            "\u{feff}商品编码,商品名称,盘号管理\nA-1,商品一,是\n\nA-2,商品二,0\n".as_bytes(),
        )
        .unwrap();
        assert_eq!(parsed.headers, ["商品编码", "商品名称", "盘号管理"]);
        assert_eq!(parsed.rows.len(), 2);
        assert_eq!(parsed.rows[0].0, 2);
        assert_eq!(parsed.rows[1].0, 4);
        assert_eq!(parsed.rows[1].1["盘号管理"], "0");
    }

    #[test]
    fn csv_rejects_duplicate_headers_and_inconsistent_columns() {
        assert!(parse("bad.csv", b"code,code\nA,B\n").is_err());
        assert!(parse("bad.csv", b"code,name\nA,B,C\n").is_err());
    }

    #[test]
    fn xlsx_reads_inline_strings_and_typed_values() {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let files = [
            (
                "[Content_Types].xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#,
            ),
            (
                "_rels/.rels",
                r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
            ),
            (
                "xl/workbook.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
            ),
            (
                "xl/worksheets/sheet1.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>商品编码</t></is></c><c r="B1" t="inlineStr"><is><t>商品名称</t></is></c><c r="C1" t="inlineStr"><is><t>盘号管理</t></is></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>XLSX-1</t></is></c><c r="B2" t="inlineStr"><is><t>Excel 商品</t></is></c><c r="C2" t="b"><v>1</v></c></row><row r="3"/><row r="4"><c r="A4" t="inlineStr"><is><t>XLSX-2</t></is></c><c r="B4" t="inlineStr"><is><t>第二行</t></is></c><c r="C4" t="b"><v>0</v></c></row></sheetData></worksheet>"#,
            ),
        ];
        for (name, content) in files {
            zip.start_file(name, zip::write::FileOptions::default())
                .unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        let content = zip.finish().unwrap().into_inner();
        let parsed = parse("skus.xlsx", &content).unwrap();
        assert_eq!(parsed.headers, ["商品编码", "商品名称", "盘号管理"]);
        assert_eq!(parsed.rows.len(), 2);
        assert_eq!(parsed.rows[0].0, 2);
        assert_eq!(parsed.rows[1].0, 4);
        assert_eq!(parsed.rows[0].1["盘号管理"], "true");
        assert_eq!(parsed.rows[1].1["盘号管理"], "false");
    }
}
