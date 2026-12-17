//! Port of `authorleads/exporter.py` — CSV and XLSX export.
//!
//! Columns (in order, from [`crate::core::schema::SPREADSHEET_COLUMNS`]):
//! Author Name, Book Title, Contact, Web_profiles, Country, State / Region,
//! Website URL, Site status, Evidence, Source URL, Scraped At.
//!
//! CSV encoding is UTF-8 **with BOM** so Excel opens it correctly. XLSX writes
//! a single sheet for the selected scope, with column widths and a frozen
//! header row. Missing fields are left empty -- never fabricated.

use std::path::Path;

use rust_xlsxwriter::{Format, Workbook, XlsxError};
use serde_json::Value;

use crate::core::schema::{
    column_labels, has_website_from_url, record_to_spreadsheet_row, truthy, SPREADSHEET_COLUMNS,
};
use crate::core::Record;

/// UTF-8 byte-order mark. Excel needs it to read the file as UTF-8.
pub const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// Which records an export includes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    All,
    NoWebsite,
    HasWebsite,
}

impl Scope {
    /// `scope` arrives as a string from the frontend; unknown -> `All`.
    pub fn parse(raw: &str) -> Self {
        match raw {
            "no_website" => Scope::NoWebsite,
            "has_website" => Scope::HasWebsite,
            _ => Scope::All,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Scope::All => "all",
            Scope::NoWebsite => "no_website",
            Scope::HasWebsite => "has_website",
        }
    }
}

fn record_has_website(record: &Record) -> bool {
    match record.get("has_website") {
        Some(Value::Null) | None => {
            let site = record
                .get("website_url")
                .or_else(|| record.get("listed_website"));
            let site = site.and_then(|v| v.as_str()).unwrap_or("");
            has_website_from_url(Some(site))
        }
        Some(value) => truthy(value),
    }
}

/// Filter records by export scope.
pub fn filter_by_scope(records: &[Record], scope: Scope) -> Vec<Record> {
    records
        .iter()
        .filter(|record| match scope {
            Scope::All => true,
            Scope::NoWebsite => !record_has_website(record),
            Scope::HasWebsite => record_has_website(record),
        })
        .cloned()
        .collect()
}

/// One CSV field, quoted only when necessary -- Python's `csv.QUOTE_MINIMAL`
/// with the default `\r\n` line terminator.
fn csv_field(value: &str) -> String {
    if value.contains(',') || value.contains('"') || value.contains('\r') || value.contains('\n') {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

/// The exact bytes `export_csv` writes (BOM included).
pub fn csv_bytes(records: &[Record], scope: Scope) -> Vec<u8> {
    let filtered = filter_by_scope(records, scope);
    let mut out = Vec::with_capacity(BOM.len() + filtered.len() * 64);
    out.extend_from_slice(&BOM);

    let header: Vec<String> = column_labels()
        .iter()
        .map(|label| csv_field(label))
        .collect();
    out.extend_from_slice(format!("{}\r\n", header.join(",")).as_bytes());

    for record in &filtered {
        let row: Vec<String> = record_to_spreadsheet_row(record);
        let line: Vec<String> = row.iter().map(|value| csv_field(value)).collect();
        out.extend_from_slice(format!("{}\r\n", line.join(",")).as_bytes());
    }
    out
}

/// Write leads to `path` as UTF-8-with-BOM CSV. Returns the row count.
pub fn export_csv(records: &[Record], path: &Path, scope: Scope) -> std::io::Result<usize> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = csv_bytes(records, scope);
    std::fs::write(path, bytes)?;
    Ok(filter_by_scope(records, scope).len())
}

/// Write leads to `path` as `.xlsx` with a frozen header and column widths.
///
/// Returns the number of rows exported for the selected scope.
pub fn export_xlsx(records: &[Record], path: &Path, scope: Scope) -> Result<usize, XlsxError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(XlsxError::IoError)?;
    }

    let selected = filter_by_scope(records, scope);

    let mut workbook = Workbook::new();
    let sheet = workbook.add_worksheet();
    sheet.set_name("Authors")?;

    let bold = Format::new().set_bold();
    for (index, label) in column_labels().iter().enumerate() {
        sheet.write_string_with_format(0, index as u16, *label, &bold)?;
    }
    // `freeze_panes="A2"`.
    sheet.set_freeze_panes(1, 0)?;

    for (row_index, record) in selected.iter().enumerate() {
        let row = record_to_spreadsheet_row(record);
        let row_number = row_index as u32 + 1;
        for (col_index, value) in row.iter().enumerate() {
            // Keep empty cells genuinely empty in Excel.
            if value.is_empty() {
                continue;
            }
            sheet.write_string(row_number, col_index as u16, value)?;
        }
    }

    for (index, column) in SPREADSHEET_COLUMNS.iter().enumerate() {
        sheet.set_column_width(index as u16, column.width as f64)?;
    }

    workbook.save(path)?;
    Ok(selected.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rec(value: Value) -> Record {
        match value {
            Value::Object(map) => map,
            _ => panic!("record must be a JSON object"),
        }
    }

    #[test]
    fn scope_parses_like_the_python_strings() {
        assert_eq!(Scope::parse("all"), Scope::All);
        assert_eq!(Scope::parse("no_website"), Scope::NoWebsite);
        assert_eq!(Scope::parse("has_website"), Scope::HasWebsite);
        assert_eq!(Scope::parse("nonsense"), Scope::All);
    }

    #[test]
    fn scope_filter_uses_the_record_flag_then_the_url() {
        let records = vec![
            rec(json!({"name": "A", "has_website": 1})),
            rec(json!({"name": "B", "has_website": 0})),
            rec(json!({"name": "C", "website_url": "https://c.example.net"})),
            rec(json!({"name": "D", "listed_website": "https://d.example.net"})),
            rec(json!({"name": "E"})),
        ];
        let names = |scope: Scope| -> Vec<String> {
            filter_by_scope(&records, scope)
                .iter()
                .map(|r| r["name"].as_str().unwrap_or("").to_string())
                .collect()
        };
        assert_eq!(names(Scope::All), vec!["A", "B", "C", "D", "E"]);
        assert_eq!(names(Scope::NoWebsite), vec!["B", "E"]);
        assert_eq!(names(Scope::HasWebsite), vec!["A", "C", "D"]);
    }

    #[test]
    fn csv_starts_with_a_bom_and_quotes_only_when_needed() {
        let records = vec![rec(json!({
            "name": "Ada, Lovelace",
            "book_title": "Notes \"on\" the Engine",
            "email": "ada@writersite.net",
            "country": "UK",
            "source_url": "https://allauthor.com/author/ada/",
        }))];
        let bytes = csv_bytes(&records, Scope::All);
        assert_eq!(&bytes[..3], &BOM);

        let text = String::from_utf8(bytes[3..].to_vec()).expect("utf-8");
        let mut lines = text.split("\r\n");
        assert_eq!(
            lines.next().unwrap(),
            "Author Name,Book Title,Contact,Web_profiles,Country,State / Region,\
             Website URL,Site status,Evidence,Source URL,Scraped At"
        );
        let row = lines.next().unwrap();
        assert!(row.starts_with(r#""Ada, Lovelace","Notes ""on"" the Engine",ada@writersite.net"#));
        // Trailing CRLF produces one empty tail element.
        assert_eq!(lines.next(), Some(""));
    }

    #[test]
    fn csv_has_one_line_per_selected_record() {
        let records = vec![
            rec(json!({"name": "A", "has_website": 1})),
            rec(json!({"name": "B", "has_website": 0})),
        ];
        let text = String::from_utf8(csv_bytes(&records, Scope::NoWebsite)[3..].to_vec()).unwrap();
        // header + one row + trailing CRLF
        assert_eq!(text.matches("\r\n").count(), 2);
    }

    #[test]
    fn csv_and_xlsx_land_on_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let records = vec![rec(json!({
            "name": "Ada",
            "book_title": "Notes",
            "email": "ada@writersite.net",
            "country": "UK",
            "source_url": "https://allauthor.com/author/ada/",
        }))];

        let csv_path = dir.path().join("out").join("authorleads.csv");
        assert_eq!(export_csv(&records, &csv_path, Scope::All).unwrap(), 1);
        let written = std::fs::read(&csv_path).unwrap();
        assert_eq!(&written[..3], &BOM);

        let xlsx_path = dir.path().join("out").join("authorleads.xlsx");
        assert_eq!(export_xlsx(&records, &xlsx_path, Scope::All).unwrap(), 1);
        let xlsx = std::fs::read(&xlsx_path).unwrap();
        // XLSX is a zip container: "PK\x03\x04".
        assert_eq!(&xlsx[..4], b"PK\x03\x04");
    }
}
