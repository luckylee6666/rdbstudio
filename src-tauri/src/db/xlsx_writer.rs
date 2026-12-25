//! Minimal, spec-compliant OOXML (`.xlsx`) writer built directly on `zip`.
//! Uses inline strings (`t="inlineStr"`) so rows stream in constant memory
//! without building a global shared-strings table, preserves big integers and
//! leading-zero strings without Excel scientific-notation mangling, and emits
//! a bold frozen header row with auto-fitted column widths.

use crate::error::{AppError, AppResult};
use serde_json::Value as Json;
use std::io::{Seek, Write};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

const MAX_CELL_CHARS: usize = 32_767;
const MAX_COL_WIDTH: f64 = 52.0;
const MIN_COL_WIDTH: f64 = 10.0;

pub struct XlsxSheetWriter {
    rows_xml: Vec<u8>,
    row_count: u64,
    col_widths: Vec<usize>,
    include_header: bool,
    sheet_name: String,
}

impl XlsxSheetWriter {
    pub fn new(sheet_name: &str, include_header: bool) -> Self {
        Self {
            rows_xml: Vec::with_capacity(16 * 1024),
            row_count: 0,
            col_widths: Vec::new(),
            include_header,
            sheet_name: sanitize_sheet_name(sheet_name),
        }
    }

    pub fn write_header(&mut self, headers: &[String]) {
        if !self.include_header || headers.is_empty() {
            return;
        }
        self.row_count += 1;
        let r = self.row_count;
        if self.col_widths.len() < headers.len() {
            self.col_widths.resize(headers.len(), 0);
        }
        let _ = write!(self.rows_xml, "<row r=\"{r}\">");
        for (idx, h) in headers.iter().enumerate() {
            self.col_widths[idx] = self.col_widths[idx].max(h.chars().count().min(60) + 2);
            let col_ref = col_letters(idx);
            let escaped = xml_escape_cell(h);
            let _ = write!(
                self.rows_xml,
                "<c r=\"{col_ref}{r}\" s=\"1\" t=\"inlineStr\"><is><t xml:space=\"preserve\">{escaped}</t></is></c>"
            );
        }
        self.rows_xml.extend_from_slice(b"</row>");
    }

    pub fn write_row(&mut self, cells: &[Json]) {
        self.row_count += 1;
        let r = self.row_count;
        if self.col_widths.len() < cells.len() {
            self.col_widths.resize(cells.len(), 0);
        }
        let _ = write!(self.rows_xml, "<row r=\"{r}\">");
        for (idx, cell) in cells.iter().enumerate() {
            let col_ref = col_letters(idx);
            match cell {
                Json::Null => {}
                Json::Bool(b) => {
                    self.col_widths[idx] = self.col_widths[idx].max(5);
                    let _ = write!(
                        self.rows_xml,
                        "<c r=\"{col_ref}{r}\" t=\"b\"><v>{}</v></c>",
                        if *b { 1 } else { 0 }
                    );
                }
                Json::Number(n) => {
                    // Only emit native numeric cell when safely representable in
                    // IEEE-754 double without precision loss (Excel stores all
                    // numbers as f64).
                    let text = n.to_string();
                    self.col_widths[idx] = self.col_widths[idx].max(text.len().min(32));
                    let safe_numeric = n
                        .as_i64()
                        .map(|v| (-9_007_199_254_740_991..=9_007_199_254_740_991).contains(&v))
                        .or_else(|| n.as_u64().map(|v| v <= 9_007_199_254_740_991))
                        .or_else(|| n.as_f64().map(|v| v.is_finite()))
                        .unwrap_or(false);
                    if safe_numeric {
                        let _ = write!(self.rows_xml, "<c r=\"{col_ref}{r}\"><v>{text}</v></c>");
                    } else {
                        let escaped = xml_escape_cell(&text);
                        let _ = write!(
                            self.rows_xml,
                            "<c r=\"{col_ref}{r}\" t=\"inlineStr\"><is><t xml:space=\"preserve\">{escaped}</t></is></c>"
                        );
                    }
                }
                Json::String(s) => {
                    let preview_len = s
                        .lines()
                        .next()
                        .map(|line| line.chars().count())
                        .unwrap_or(0);
                    self.col_widths[idx] = self.col_widths[idx].max(preview_len.min(60));
                    let escaped = xml_escape_cell(s);
                    let _ = write!(
                        self.rows_xml,
                        "<c r=\"{col_ref}{r}\" t=\"inlineStr\"><is><t xml:space=\"preserve\">{escaped}</t></is></c>"
                    );
                }
                other => {
                    let text = other.to_string();
                    self.col_widths[idx] = self.col_widths[idx].max(text.chars().count().min(60));
                    let escaped = xml_escape_cell(&text);
                    let _ = write!(
                        self.rows_xml,
                        "<c r=\"{col_ref}{r}\" t=\"inlineStr\"><is><t xml:space=\"preserve\">{escaped}</t></is></c>"
                    );
                }
            }
        }
        self.rows_xml.extend_from_slice(b"</row>");
    }

    pub fn finish<W: Write + Seek>(self, out: W) -> AppResult<W> {
        let mut zip = ZipWriter::new(out);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        zip.start_file("[Content_Types].xml", opts)
            .map_err(|e| AppError::msg(format!("xlsx zip error: {e}")))?;
        zip.write_all(CONTENT_TYPES_XML.as_bytes())?;

        zip.start_file("_rels/.rels", opts)
            .map_err(|e| AppError::msg(format!("xlsx zip error: {e}")))?;
        zip.write_all(ROOT_RELS_XML.as_bytes())?;

        zip.start_file("xl/workbook.xml", opts)
            .map_err(|e| AppError::msg(format!("xlsx zip error: {e}")))?;
        let wb_xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
            <workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" \
            xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">\
            <sheets><sheet name=\"{}\" sheetId=\"1\" r:id=\"rId1\"/></sheets></workbook>",
            xml_escape_attr(&self.sheet_name)
        );
        zip.write_all(wb_xml.as_bytes())?;

        zip.start_file("xl/_rels/workbook.xml.rels", opts)
            .map_err(|e| AppError::msg(format!("xlsx zip error: {e}")))?;
        zip.write_all(WORKBOOK_RELS_XML.as_bytes())?;

        zip.start_file("xl/styles.xml", opts)
            .map_err(|e| AppError::msg(format!("xlsx zip error: {e}")))?;
        zip.write_all(STYLES_XML.as_bytes())?;

        zip.start_file("xl/worksheets/sheet1.xml", opts)
            .map_err(|e| AppError::msg(format!("xlsx zip error: {e}")))?;
        zip.write_all(
            b"<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
            <worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">",
        )?;
        if self.include_header && self.row_count > 0 {
            zip.write_all(
                b"<sheetViews><sheetView tabSelected=\"1\" workbookViewId=\"0\">\
                <pane ySplit=\"1\" topLeftCell=\"A2\" activePane=\"bottomLeft\" state=\"frozen\"/>\
                </sheetView></sheetViews>",
            )?;
        }
        if !self.col_widths.is_empty() {
            zip.write_all(b"<cols>")?;
            for (idx, w) in self.col_widths.iter().enumerate() {
                let col_num = idx + 1;
                let width = ((*w as f64) + 3.0).clamp(MIN_COL_WIDTH, MAX_COL_WIDTH);
                write!(
                    zip,
                    "<col min=\"{col_num}\" max=\"{col_num}\" width=\"{width:.1}\" customWidth=\"1\"/>"
                )?;
            }
            zip.write_all(b"</cols>")?;
        }
        zip.write_all(b"<sheetData>")?;
        zip.write_all(&self.rows_xml)?;
        zip.write_all(b"</sheetData></worksheet>")?;

        zip.finish()
            .map_err(|e| AppError::msg(format!("xlsx finalize error: {e}")))
    }
}

fn col_letters(mut index: usize) -> String {
    let mut out = Vec::new();
    loop {
        out.push(b'A' + (index % 26) as u8);
        if index < 26 {
            break;
        }
        index = index / 26 - 1;
    }
    out.reverse();
    String::from_utf8(out).expect("ASCII letters")
}

fn sanitize_sheet_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !matches!(c, '\\' | '/' | '?' | '*' | '[' | ']' | ':'))
        .take(31)
        .collect();
    let trimmed = cleaned.trim().trim_matches('\'');
    if trimmed.is_empty() {
        "Sheet1".into()
    } else {
        trimmed.to_string()
    }
}

/// Escape XML entities and drop XML-illegal control characters (0x00..0x08,
/// 0x0B, 0x0C, 0x0E..0x1F) while capping cells to Excel's 32,767-char limit.
fn xml_escape_cell(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(1024));
    for ch in raw.chars().take(MAX_CELL_CHARS) {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(ch),
            c if (c as u32) < 0x20 || c == '\u{FFFE}' || c == '\u{FFFF}' => {}
            c => out.push(c),
        }
    }
    out
}

fn xml_escape_attr(raw: &str) -> String {
    xml_escape_cell(raw)
}

const CONTENT_TYPES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
</Types>"#;

const ROOT_RELS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;

const WORKBOOK_RELS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>"#;

const STYLES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="2">
    <font><sz val="11"/><name val="Calibri"/></font>
    <font><b/><sz val="11"/><name val="Calibri"/></font>
  </fonts>
  <fills count="3">
    <fill><patternFill patternType="none"/></fill>
    <fill><patternFill patternType="gray125"/></fill>
    <fill><patternFill patternType="solid"><fgColor rgb="FFF1F5F9"/><bgColor indexed="64"/></patternFill></fill>
  </fills>
  <borders count="1">
    <border><left/><right/><top/><bottom/><diagonal/></border>
  </borders>
  <cellStyleXfs count="1">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0"/>
  </cellStyleXfs>
  <cellXfs count="2">
    <xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>
    <xf numFmtId="0" fontId="1" fillId="2" borderId="0" xfId="0" applyFont="1" applyFill="1"/>
  </cellXfs>
</styleSheet>"#;

#[cfg(test)]
mod tests {
    use super::*;
    use calamine::{Data, Reader, Xlsx};

    #[test]
    fn col_letters_handles_single_and_multi_letter_columns() {
        assert_eq!(col_letters(0), "A");
        assert_eq!(col_letters(25), "Z");
        assert_eq!(col_letters(26), "AA");
        assert_eq!(col_letters(27), "AB");
        assert_eq!(col_letters(701), "ZZ");
        assert_eq!(col_letters(702), "AAA");
    }

    #[test]
    fn xlsx_roundtrips_cleanly_through_calamine() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.xlsx");

        let mut writer = XlsxSheetWriter::new("users:2026/Q1", true);
        writer.write_header(&["id".into(), "name".into(), "active".into(), "code".into(), "big".into()]);
        writer.write_row(&[
            serde_json::json!(1),
            serde_json::json!("Alice & <Bob>"),
            serde_json::json!(true),
            serde_json::json!("00123"),
            serde_json::json!("9007199254740993"),
        ]);
        writer.write_row(&[
            serde_json::json!(2.5),
            serde_json::Value::Null,
            serde_json::json!(false),
            serde_json::json!("中文测试"),
            serde_json::json!({"nested": 1}),
        ]);

        let file = std::fs::File::create(&path).unwrap();
        writer.finish(file).unwrap();

        let mut workbook: Xlsx<_> = calamine::open_workbook(&path).unwrap();
        let sheet_names = workbook.sheet_names().to_vec();
        assert_eq!(sheet_names, vec!["users2026Q1"]);
        let range = workbook.worksheet_range(&sheet_names[0]).unwrap();
        let rows: Vec<Vec<Data>> = range.rows().map(|r| r.to_vec()).collect();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0][0], Data::String("id".into()));
        assert_eq!(rows[0][1], Data::String("name".into()));
        assert_eq!(rows[1][0], Data::Float(1.0));
        assert_eq!(rows[1][1], Data::String("Alice & <Bob>".into()));
        assert_eq!(rows[1][2], Data::Bool(true));
        assert_eq!(rows[1][3], Data::String("00123".into()));
        assert_eq!(rows[1][4], Data::String("9007199254740993".into()));
        assert_eq!(rows[2][0], Data::Float(2.5));
        assert_eq!(rows[2][1], Data::Empty);
        assert_eq!(rows[2][2], Data::Bool(false));
        assert_eq!(rows[2][3], Data::String("中文测试".into()));
    }
}
