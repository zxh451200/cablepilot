use crate::domain::import::{
    MAX_IMPORT_BYTES, MAX_IMPORT_CELL_CHARS, MAX_IMPORT_COLUMNS, MAX_IMPORT_ROWS,
};
use crate::AppError;
use calamine::{DataRef, Reader, Xlsx};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::io::{BufReader, Cursor, Read};

const MAX_IMPORT_TOTAL_CELL_BYTES: usize = 16 * 1024 * 1024;
const MAX_XLSX_ENTRIES: usize = 1_024;
const MAX_XLSX_UNCOMPRESSED_BYTES: u64 = 64 * 1024 * 1024;
const MAX_XLSX_SHARED_STRINGS_BYTES: u64 = 8 * 1024 * 1024;
const MAX_XLSX_METADATA_BYTES: u64 = 1024 * 1024;
const MAX_XLSX_WORKSHEET_BYTES: u64 = 32 * 1024 * 1024;
const CSV_READ_BUFFER_BYTES: usize = 8 * 1024;

pub(crate) struct ParsedImport {
    pub headers: Vec<String>,
    pub rows: Vec<(usize, Value)>,
}

#[derive(Debug, Clone, Copy)]
struct ParseLimits {
    max_file_bytes: usize,
    max_rows: usize,
    max_columns: usize,
    max_cell_chars: usize,
    max_cell_bytes: usize,
    max_total_cell_bytes: usize,
    max_xlsx_entries: usize,
    max_xlsx_uncompressed_bytes: u64,
    max_xlsx_shared_strings_bytes: u64,
    max_xlsx_metadata_bytes: u64,
    max_xlsx_worksheet_bytes: u64,
}

impl Default for ParseLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: MAX_IMPORT_BYTES,
            max_rows: MAX_IMPORT_ROWS,
            max_columns: MAX_IMPORT_COLUMNS,
            max_cell_chars: MAX_IMPORT_CELL_CHARS,
            max_cell_bytes: MAX_IMPORT_CELL_CHARS * 4,
            max_total_cell_bytes: MAX_IMPORT_TOTAL_CELL_BYTES,
            max_xlsx_entries: MAX_XLSX_ENTRIES,
            max_xlsx_uncompressed_bytes: MAX_XLSX_UNCOMPRESSED_BYTES,
            max_xlsx_shared_strings_bytes: MAX_XLSX_SHARED_STRINGS_BYTES,
            max_xlsx_metadata_bytes: MAX_XLSX_METADATA_BYTES,
            max_xlsx_worksheet_bytes: MAX_XLSX_WORKSHEET_BYTES,
        }
    }
}

struct ImportBudget {
    limits: ParseLimits,
    total_cell_bytes: usize,
}

impl ImportBudget {
    fn new(limits: ParseLimits) -> Self {
        Self {
            limits,
            total_cell_bytes: 0,
        }
    }

    fn add_cell(&mut self, byte_len: usize) -> Result<(), AppError> {
        if byte_len > self.limits.max_cell_bytes {
            return Err(AppError::Validation(format!(
                "单元格编码后大小不能超过 {} KiB",
                self.limits.max_cell_bytes / 1024
            )));
        }
        self.total_cell_bytes = self
            .total_cell_bytes
            .checked_add(byte_len)
            .ok_or_else(|| AppError::Validation("导入单元格总大小超过上限".into()))?;
        if self.total_cell_bytes > self.limits.max_total_cell_bytes {
            return Err(AppError::Validation(format!(
                "导入单元格总大小不能超过 {} MiB",
                self.limits.max_total_cell_bytes / 1024 / 1024
            )));
        }
        Ok(())
    }
}

pub(crate) fn parse(file_name: &str, content: &[u8]) -> Result<ParsedImport, AppError> {
    let mut rows = Vec::new();
    let headers = parse_with(file_name, content, |row_no, raw| {
        rows.push((row_no, raw));
        Ok(())
    })?;
    Ok(ParsedImport { headers, rows })
}

/// Parses one record at a time. The caller owns buffering and persistence, so the
/// parser never accumulates the complete worksheet or CSV in memory.
pub(crate) fn parse_with(
    file_name: &str,
    content: &[u8],
    mut row_sink: impl FnMut(usize, Value) -> Result<(), AppError>,
) -> Result<Vec<String>, AppError> {
    parse_with_limits(file_name, content, ParseLimits::default(), &mut row_sink)
}

fn parse_with_limits(
    file_name: &str,
    content: &[u8],
    limits: ParseLimits,
    row_sink: &mut impl FnMut(usize, Value) -> Result<(), AppError>,
) -> Result<Vec<String>, AppError> {
    if content.is_empty() || content.len() > limits.max_file_bytes {
        return Err(AppError::Validation(format!(
            "导入文件不能为空且不能超过 {} MiB",
            limits.max_file_bytes / 1024 / 1024
        )));
    }
    if file_name.to_ascii_lowercase().ends_with(".csv") {
        parse_csv(content, limits, row_sink)
    } else {
        parse_xlsx(content, limits, row_sink)
    }
}

fn parse_csv(
    content: &[u8],
    limits: ParseLimits,
    row_sink: &mut impl FnMut(usize, Value) -> Result<(), AppError>,
) -> Result<Vec<String>, AppError> {
    let mut parser = CsvParser::new(content, limits)?;
    let (_, fields) = parser
        .next_record()?
        .ok_or_else(|| AppError::Validation("CSV 缺少表头".into()))?;
    let headers = normalize_headers(fields.into_iter(), limits.max_columns)?;
    let mut data_rows = 0_usize;
    while let Some((line_no, fields)) = parser.next_record()? {
        if fields.iter().all(|value| value.trim().is_empty()) {
            continue;
        }
        if data_rows == limits.max_rows {
            return Err(AppError::Validation(format!(
                "导入数据行不能超过 {}",
                limits.max_rows
            )));
        }
        if fields.len() != headers.len() {
            return Err(AppError::Validation(format!(
                "CSV 第 {line_no} 行列数与表头不一致"
            )));
        }
        let raw = row_value(&headers, fields.into_iter(), limits.max_cell_chars)?;
        row_sink(line_no, raw)?;
        data_rows += 1;
    }
    Ok(headers)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CsvState {
    StartField,
    Unquoted,
    Quoted,
    AfterQuote,
}

struct CsvParser<'a> {
    reader: BufReader<&'a [u8]>,
    read_buffer: [u8; CSV_READ_BUFFER_BYTES],
    buffer_pos: usize,
    buffer_len: usize,
    limits: ParseLimits,
    budget: ImportBudget,
    state: CsvState,
    field: Vec<u8>,
    fields: Vec<String>,
    line_no: usize,
    record_line_no: usize,
    record_active: bool,
    skip_lf: bool,
    previous_was_cr: bool,
}

impl<'a> CsvParser<'a> {
    fn new(content: &'a [u8], limits: ParseLimits) -> Result<Self, AppError> {
        let start = if content.starts_with(&[0xEF, 0xBB, 0xBF]) {
            3
        } else {
            0
        };
        std::str::from_utf8(&content[start..])
            .map_err(|_| AppError::Validation("CSV 必须是有效 UTF-8 文本".into()))?;
        Ok(Self {
            reader: BufReader::with_capacity(CSV_READ_BUFFER_BYTES, &content[start..]),
            read_buffer: [0; CSV_READ_BUFFER_BYTES],
            buffer_pos: 0,
            buffer_len: 0,
            budget: ImportBudget::new(limits),
            limits,
            state: CsvState::StartField,
            field: Vec::new(),
            fields: Vec::new(),
            line_no: 1,
            record_line_no: 1,
            record_active: false,
            skip_lf: false,
            previous_was_cr: false,
        })
    }

    fn next_record(&mut self) -> Result<Option<(usize, Vec<String>)>, AppError> {
        loop {
            if self.buffer_pos == self.buffer_len {
                let read = self
                    .reader
                    .read(&mut self.read_buffer)
                    .map_err(|error| AppError::Validation(format!("CSV 无法读取：{error}")))?;
                self.buffer_pos = 0;
                self.buffer_len = read;
                if read == 0 {
                    if self.state == CsvState::Quoted {
                        return Err(self.error("引号字段未结束"));
                    }
                    if !self.record_active {
                        return Ok(None);
                    }
                    return self.finish_record().map(Some);
                }
            }
            while self.buffer_pos < self.buffer_len {
                let byte = self.read_buffer[self.buffer_pos];
                self.buffer_pos += 1;
                if self.skip_lf {
                    self.skip_lf = false;
                    if byte == b'\n' {
                        continue;
                    }
                }
                if !self.record_active {
                    self.record_line_no = self.line_no;
                    self.record_active = true;
                }
                self.advance_line(byte);
                match self.state {
                    CsvState::StartField => match byte {
                        b',' => self.finish_field()?,
                        b'"' => self.state = CsvState::Quoted,
                        b'\r' | b'\n' => {
                            self.skip_lf = byte == b'\r';
                            return self.finish_record().map(Some);
                        }
                        _ => {
                            self.push_field_byte(byte)?;
                            self.state = CsvState::Unquoted;
                        }
                    },
                    CsvState::Unquoted => match byte {
                        b',' => {
                            self.finish_field()?;
                            self.state = CsvState::StartField;
                        }
                        b'\r' | b'\n' => {
                            self.skip_lf = byte == b'\r';
                            return self.finish_record().map(Some);
                        }
                        b'"' => return Err(self.error("未加引号的字段含有引号")),
                        _ => self.push_field_byte(byte)?,
                    },
                    CsvState::Quoted => match byte {
                        b'"' => self.state = CsvState::AfterQuote,
                        _ => self.push_field_byte(byte)?,
                    },
                    CsvState::AfterQuote => match byte {
                        b'"' => {
                            self.push_field_byte(byte)?;
                            self.state = CsvState::Quoted;
                        }
                        b',' => {
                            self.finish_field()?;
                            self.state = CsvState::StartField;
                        }
                        b'\r' | b'\n' => {
                            self.skip_lf = byte == b'\r';
                            return self.finish_record().map(Some);
                        }
                        _ => return Err(self.error("结束引号后存在多余字符")),
                    },
                }
            }
        }
    }

    fn advance_line(&mut self, byte: u8) {
        if self.previous_was_cr {
            self.previous_was_cr = false;
            if byte != b'\n' {
                self.count_newline(byte);
            }
        } else {
            self.count_newline(byte);
        }
    }

    fn count_newline(&mut self, byte: u8) {
        match byte {
            b'\r' => {
                self.line_no += 1;
                self.previous_was_cr = true;
            }
            b'\n' => self.line_no += 1,
            _ => {}
        }
    }

    fn push_field_byte(&mut self, byte: u8) -> Result<(), AppError> {
        if byte == 0 {
            return Err(self.error("含有非法二进制字符"));
        }
        if self.field.len() >= self.limits.max_cell_bytes {
            return Err(AppError::Validation(format!(
                "单元格编码后大小不能超过 {} KiB",
                self.limits.max_cell_bytes / 1024
            )));
        }
        self.field.push(byte);
        Ok(())
    }

    fn finish_field(&mut self) -> Result<(), AppError> {
        if self.fields.len() >= self.limits.max_columns {
            return Err(AppError::Validation(format!(
                "导入列数不能超过 {}",
                self.limits.max_columns
            )));
        }
        let bytes = std::mem::take(&mut self.field);
        self.budget.add_cell(bytes.len())?;
        let value = String::from_utf8(bytes)
            .map_err(|_| AppError::Validation("CSV 必须是有效 UTF-8 文本".into()))?;
        self.fields.push(value);
        Ok(())
    }

    fn finish_record(&mut self) -> Result<(usize, Vec<String>), AppError> {
        self.finish_field()?;
        let line_no = self.record_line_no;
        let fields = std::mem::take(&mut self.fields);
        self.state = CsvState::StartField;
        self.record_active = false;
        self.skip_lf = false;
        Ok((line_no, fields))
    }

    fn error(&self, message: &str) -> AppError {
        AppError::Validation(format!("CSV 第 {} 行无法解析：{message}", self.line_no))
    }
}

fn parse_xlsx(
    content: &[u8],
    limits: ParseLimits,
    row_sink: &mut impl FnMut(usize, Value) -> Result<(), AppError>,
) -> Result<Vec<String>, AppError> {
    validate_xlsx_archive(content, limits)?;
    let mut workbook: Xlsx<_> = Xlsx::new(Cursor::new(content))
        .map_err(|error| AppError::Validation(format!("XLSX 工作簿无法打开：{error}")))?;
    let sheet = workbook
        .sheet_names()
        .first()
        .cloned()
        .ok_or_else(|| AppError::Validation("XLSX 至少需要一个工作表".into()))?;
    let mut cells = workbook
        .worksheet_cells_reader(&sheet)
        .map_err(|error| AppError::Validation(format!("XLSX 工作表无法读取：{error}")))?;
    let mut rows = XlsxRows::new(limits);
    loop {
        match cells.next_cell() {
            Ok(Some(cell)) => {
                let (row, column) = cell.get_position();
                if let Some(completed) = rows.push(
                    row as usize + 1,
                    column as usize,
                    &cell_text(cell.get_value()),
                )? {
                    row_sink(completed.0, completed.1)?;
                }
            }
            Ok(None) => break,
            Err(error) => {
                return Err(AppError::Validation(format!(
                    "XLSX 工作表无法读取：{error}"
                )))
            }
        }
    }
    if let Some((row_no, raw)) = rows.finish()? {
        row_sink(row_no, raw)?;
    }
    rows.headers
        .take()
        .ok_or_else(|| AppError::Validation("XLSX 缺少表头".into()))
}

struct XlsxRows {
    limits: ParseLimits,
    budget: ImportBudget,
    headers: Option<Vec<String>>,
    current_row_no: usize,
    cells: Vec<String>,
    data_rows: usize,
}

impl XlsxRows {
    fn new(limits: ParseLimits) -> Self {
        Self {
            budget: ImportBudget::new(limits),
            limits,
            headers: None,
            current_row_no: 0,
            cells: Vec::new(),
            data_rows: 0,
        }
    }

    fn push(
        &mut self,
        row_no: usize,
        column: usize,
        text: &str,
    ) -> Result<Option<(usize, Value)>, AppError> {
        if column >= self.limits.max_columns {
            return Err(AppError::Validation(format!(
                "导入列数不能超过 {}",
                self.limits.max_columns
            )));
        }
        if self.current_row_no != 0 && row_no < self.current_row_no {
            return Err(AppError::Validation("XLSX 工作表行顺序无效".into()));
        }
        let completed = if self.current_row_no == 0 {
            self.current_row_no = row_no;
            None
        } else if row_no == self.current_row_no {
            None
        } else {
            let completed = self.finish_row()?;
            self.current_row_no = row_no;
            completed
        };
        self.budget.add_cell(text.len())?;
        if self.cells.len() <= column {
            self.cells.resize(column + 1, String::new());
        }
        self.cells[column] = text.to_string();
        Ok(completed)
    }

    fn finish(&mut self) -> Result<Option<(usize, Value)>, AppError> {
        self.finish_row()
    }

    fn finish_row(&mut self) -> Result<Option<(usize, Value)>, AppError> {
        if self.current_row_no == 0 {
            return Ok(None);
        }
        let row_no = self.current_row_no;
        let cells = std::mem::take(&mut self.cells);
        self.current_row_no = 0;
        if self.headers.is_none() {
            self.headers = Some(normalize_headers(
                cells.into_iter(),
                self.limits.max_columns,
            )?);
            return Ok(None);
        }
        if cells.iter().all(|value| value.trim().is_empty()) {
            return Ok(None);
        }
        if self.data_rows == self.limits.max_rows {
            return Err(AppError::Validation(format!(
                "导入数据行不能超过 {}",
                self.limits.max_rows
            )));
        }
        let headers = self.headers.as_ref().expect("headers checked above");
        if cells.len() > headers.len() {
            return Err(AppError::Validation(format!(
                "XLSX 第 {row_no} 行列数与表头不一致"
            )));
        }
        let raw = row_value(headers, cells.into_iter(), self.limits.max_cell_chars)?;
        self.data_rows += 1;
        Ok(Some((row_no, raw)))
    }
}

fn validate_xlsx_archive(content: &[u8], limits: ParseLimits) -> Result<(), AppError> {
    let mut archive = zip::ZipArchive::new(Cursor::new(content))
        .map_err(|error| AppError::Validation(format!("XLSX 压缩包无法打开：{error}")))?;
    if archive.len() > limits.max_xlsx_entries {
        return Err(AppError::Validation("XLSX 压缩包条目过多".into()));
    }
    let mut total = 0_u64;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|error| AppError::Validation(format!("XLSX 压缩包条目无法读取：{error}")))?;
        let size = entry.size();
        let name = entry.name();
        if name == "xl/sharedStrings.xml" && size > limits.max_xlsx_shared_strings_bytes {
            return Err(AppError::Validation(format!(
                "XLSX 共享字符串表超过 {} MiB 上限",
                limits.max_xlsx_shared_strings_bytes / 1024 / 1024
            )));
        }
        if name.starts_with("xl/worksheets/")
            && name.ends_with(".xml")
            && size > limits.max_xlsx_worksheet_bytes
        {
            return Err(AppError::Validation(format!(
                "XLSX 工作表超过 {} MiB 上限",
                limits.max_xlsx_worksheet_bytes / 1024 / 1024
            )));
        }
        if (name == "xl/workbook.xml"
            || name == "xl/styles.xml"
            || name.starts_with("xl/_rels/")
            || name == "[Content_Types].xml")
            && size > limits.max_xlsx_metadata_bytes
        {
            return Err(AppError::Validation(format!(
                "XLSX 元数据超过 {} MiB 上限",
                limits.max_xlsx_metadata_bytes / 1024 / 1024
            )));
        }
        total = total
            .checked_add(size)
            .ok_or_else(|| AppError::Validation("XLSX 解压后大小超过上限".into()))?;
        if total > limits.max_xlsx_uncompressed_bytes {
            return Err(AppError::Validation(format!(
                "XLSX 解压后大小超过 {} MiB 上限",
                limits.max_xlsx_uncompressed_bytes / 1024 / 1024
            )));
        }
    }
    Ok(())
}

fn normalize_headers(
    headers: impl Iterator<Item = String>,
    max_columns: usize,
) -> Result<Vec<String>, AppError> {
    let headers: Vec<_> = headers
        .map(|header| header.trim().trim_start_matches('\u{feff}').to_string())
        .collect();
    if headers.is_empty() || headers.len() > max_columns {
        return Err(AppError::Validation(format!(
            "导入列数必须在 1–{max_columns} 之间"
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

fn row_value(
    headers: &[String],
    values: impl Iterator<Item = String>,
    max_cell_chars: usize,
) -> Result<Value, AppError> {
    let mut row = Map::new();
    for (header, value) in headers.iter().zip(values) {
        let value = value.trim();
        if value.chars().count() > max_cell_chars {
            return Err(AppError::Validation(format!(
                "列 {header} 的单元格不能超过 {max_cell_chars} 字符"
            )));
        }
        row.insert(header.clone(), Value::String(value.to_string()));
    }
    Ok(Value::Object(row))
}

fn cell_text(cell: &DataRef<'_>) -> String {
    match cell {
        DataRef::Empty => String::new(),
        DataRef::String(value) | DataRef::DateTimeIso(value) | DataRef::DurationIso(value) => {
            value.clone()
        }
        DataRef::SharedString(value) => (*value).to_string(),
        DataRef::Int(value) => value.to_string(),
        DataRef::Float(value) => value.to_string(),
        DataRef::Bool(value) => value.to_string(),
        DataRef::DateTime(value) => value.to_string(),
        DataRef::Error(value) => format!("#{value:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn xlsx_file(sheet: &str, extra_files: &[(&str, &str)]) -> Vec<u8> {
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
            ("xl/worksheets/sheet1.xml", sheet),
        ];
        for (name, content) in files {
            zip.start_file(name, zip::write::FileOptions::default())
                .unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        for (name, content) in extra_files {
            zip.start_file(*name, zip::write::FileOptions::default())
                .unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    fn worksheet(rows: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>{rows}</sheetData></worksheet>"#
        )
    }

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
    fn csv_streams_quoted_multiline_records_with_physical_line_numbers() {
        let content = b"code,name\r\nA-1,\"first\r\nsecond\"\r\nA-2,last\r\n";
        let mut seen = Vec::new();
        let headers = parse_with("skus.csv", content, |row_no, raw| {
            seen.push((row_no, raw));
            Ok(())
        })
        .unwrap();
        assert_eq!(headers, ["code", "name"]);
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].0, 2);
        assert_eq!(seen[0].1["name"], "first\r\nsecond");
        assert_eq!(seen[1].0, 4);
    }

    #[test]
    fn csv_rejects_duplicate_headers_and_inconsistent_columns() {
        assert!(parse("bad.csv", b"code,code\nA,B\n").is_err());
        assert!(parse("bad.csv", b"code,name\nA,B,C\n").is_err());
    }

    #[test]
    fn csv_enforces_field_column_row_and_total_cell_budgets() {
        let limits = ParseLimits {
            max_cell_bytes: 8,
            ..ParseLimits::default()
        };
        assert!(parse_with_limits(
            "skus.csv",
            b"code,name\nA,123456789\n",
            limits,
            &mut |_, _| Ok(())
        )
        .is_err());

        let limits = ParseLimits {
            max_columns: 1,
            ..ParseLimits::default()
        };
        assert!(
            parse_with_limits("skus.csv", b"code,name\nA,B\n", limits, &mut |_, _| Ok(())).is_err()
        );

        let limits = ParseLimits {
            max_rows: 1,
            ..ParseLimits::default()
        };
        assert!(
            parse_with_limits("skus.csv", b"code\nA\nB\n", limits, &mut |_, _| Ok(())).is_err()
        );

        let limits = ParseLimits {
            max_total_cell_bytes: 8,
            ..ParseLimits::default()
        };
        assert!(parse_with_limits(
            "skus.csv",
            b"code,name\nA-1234,B-1234\n",
            limits,
            &mut |_, _| Ok(())
        )
        .is_err());
    }

    #[test]
    fn xlsx_reads_inline_strings_and_typed_values() {
        let sheet = worksheet(
            r#"<row r="1"><c r="A1" t="inlineStr"><is><t>商品编码</t></is></c><c r="B1" t="inlineStr"><is><t>商品名称</t></is></c><c r="C1" t="inlineStr"><is><t>盘号管理</t></is></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>XLSX-1</t></is></c><c r="B2" t="inlineStr"><is><t>Excel 商品</t></is></c><c r="C2" t="b"><v>1</v></c></row><row r="3"/><row r="4"><c r="A4" t="inlineStr"><is><t>XLSX-2</t></is></c><c r="B4" t="inlineStr"><is><t>第二行</t></is></c><c r="C4" t="b"><v>0</v></c></row>"#,
        );
        let content = xlsx_file(&sheet, &[]);
        let parsed = parse("skus.xlsx", &content).unwrap();
        assert_eq!(parsed.headers, ["商品编码", "商品名称", "盘号管理"]);
        assert_eq!(parsed.rows.len(), 2);
        assert_eq!(parsed.rows[0].0, 2);
        assert_eq!(parsed.rows[1].0, 4);
        assert_eq!(parsed.rows[0].1["盘号管理"], "true");
        assert_eq!(parsed.rows[1].1["盘号管理"], "false");
    }

    #[test]
    fn xlsx_streams_shared_strings_and_sparse_rows() {
        let sheet = worksheet(
            r#"<row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="inlineStr"><is><t>name</t></is></c></row><row r="3"><c r="A3" t="s"><v>1</v></c><c r="B3" t="str"><v>sparse</v></c></row>"#,
        );
        let content = xlsx_file(
            &sheet,
            &[(
                "xl/sharedStrings.xml",
                r#"<sst count="2" uniqueCount="2"><si><t>code</t></si><si><t>A-1</t></si></sst>"#,
            )],
        );
        let mut seen = Vec::new();
        let headers = parse_with("skus.xlsx", &content, |row_no, raw| {
            seen.push((row_no, raw));
            Ok(())
        })
        .unwrap();
        assert_eq!(headers, ["code", "name"]);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, 3);
        assert_eq!(seen[0].1["code"], "A-1");
        assert_eq!(seen[0].1["name"], "sparse");
    }

    #[test]
    fn xlsx_enforces_row_column_cell_and_total_cell_budgets() {
        let two_rows = worksheet(
            r#"<row r="1"><c r="A1" t="inlineStr"><is><t>code</t></is></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>A</t></is></c></row><row r="3"><c r="A3" t="inlineStr"><is><t>B</t></is></c></row>"#,
        );
        let content = xlsx_file(&two_rows, &[]);
        let limits = ParseLimits {
            max_rows: 1,
            ..ParseLimits::default()
        };
        assert!(parse_with_limits("skus.xlsx", &content, limits, &mut |_, _| Ok(())).is_err());

        let wide_row = worksheet(
            r#"<row r="1"><c r="A1" t="inlineStr"><is><t>a</t></is></c><c r="B1" t="inlineStr"><is><t>b</t></is></c></row>"#,
        );
        let content = xlsx_file(&wide_row, &[]);
        let limits = ParseLimits {
            max_columns: 1,
            ..ParseLimits::default()
        };
        assert!(parse_with_limits("skus.xlsx", &content, limits, &mut |_, _| Ok(())).is_err());

        let long_cell =
            worksheet(r#"<row r="1"><c r="A1" t="inlineStr"><is><t>too-long</t></is></c></row>"#);
        let content = xlsx_file(&long_cell, &[]);
        let limits = ParseLimits {
            max_cell_bytes: 4,
            ..ParseLimits::default()
        };
        assert!(parse_with_limits("skus.xlsx", &content, limits, &mut |_, _| Ok(())).is_err());

        let limits = ParseLimits {
            max_total_cell_bytes: 4,
            ..ParseLimits::default()
        };
        assert!(parse_with_limits("skus.xlsx", &content, limits, &mut |_, _| Ok(())).is_err());
    }

    #[test]
    fn xlsx_rejects_entry_total_and_shared_string_part_budgets() {
        let sheet = worksheet(r#"<row r="1"><c r="A1" t="s"><v>0</v></c></row>"#);
        let content = xlsx_file(
            &sheet,
            &[(
                "xl/sharedStrings.xml",
                r#"<sst count="1" uniqueCount="1"><si><t>code</t></si></sst>"#,
            )],
        );
        let limits = ParseLimits {
            max_xlsx_entries: 1,
            ..ParseLimits::default()
        };
        assert!(parse_with_limits("skus.xlsx", &content, limits, &mut |_, _| Ok(())).is_err());

        let limits = ParseLimits {
            max_xlsx_uncompressed_bytes: 1,
            ..ParseLimits::default()
        };
        assert!(parse_with_limits("skus.xlsx", &content, limits, &mut |_, _| Ok(())).is_err());

        let limits = ParseLimits {
            max_xlsx_shared_strings_bytes: 1,
            ..ParseLimits::default()
        };
        assert!(parse_with_limits("skus.xlsx", &content, limits, &mut |_, _| Ok(())).is_err());
    }
}
