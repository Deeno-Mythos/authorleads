//! Byte-for-byte fidelity check for the Python -> Rust sidecar port.
//!
//! `tools/make_golden_fixtures.py` records the output of the Python reference
//! implementations (schema / filters / phonemail) over a fixed set of inputs.
//! This test replays those inputs through the Rust port and asserts equality, so
//! a port of a module cannot silently change extraction or formatting.
//!
//! Regenerate the fixture after changing any ported Python module::
//!
//!     python tools/make_golden_fixtures.py

use authorleads::core::{filters, phonemail, schema, Record};
use serde_json::Value;

fn fixtures() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("golden.json");
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&text).expect("golden.json must be valid JSON")
}

fn record(value: &Value) -> Record {
    value
        .as_object()
        .unwrap_or_else(|| panic!("record must be a JSON object, got {value}"))
        .clone()
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("expected a JSON array")
        .iter()
        .map(|v| v.as_str().expect("row cell must be a string").to_string())
        .collect()
}

#[test]
fn golden_schema_columns_match() {
    let fx = fixtures();
    let cols = fx["schema"]["columns"]
        .as_array()
        .expect("schema.columns array");
    assert_eq!(cols.len(), schema::SPREADSHEET_COLUMNS.len());
    for (got, want) in schema::SPREADSHEET_COLUMNS.iter().zip(cols) {
        assert_eq!(got.key, want["key"].as_str().unwrap(), "column key");
        assert_eq!(got.label, want["label"].as_str().unwrap(), "column label");
        assert_eq!(
            got.width as u64,
            want["width"].as_u64().unwrap(),
            "column width"
        );
        assert_eq!(
            got.editable,
            want["editable"].as_bool().unwrap(),
            "column editable"
        );
    }
}

#[test]
fn golden_spreadsheet_rows_match() {
    let fx = fixtures();
    for case in fx["schema"]["rows"].as_array().expect("schema.rows array") {
        let r = record(&case["record"]);
        let got = schema::record_to_spreadsheet_row(&r);
        let want = strings(&case["row"]);
        assert_eq!(got, want, "row mismatch for record {}", case["record"]);
    }
}

#[test]
fn golden_contact_selection_matches() {
    let fx = fixtures();
    for case in fx["contacts"].as_array().expect("contacts array") {
        let r = record(&case["record"]);
        assert_eq!(
            schema::select_contact(&r),
            case["contact"].as_str().unwrap(),
            "select_contact mismatch for {}",
            case["record"]
        );
        assert_eq!(
            schema::format_web_profiles(&r),
            case["web_profiles"].as_str().unwrap(),
            "format_web_profiles mismatch for {}",
            case["record"]
        );
        assert_eq!(
            schema::select_email_or_contact(&r),
            case["email_or_contact"].as_str().unwrap(),
            "select_email_or_contact mismatch for {}",
            case["record"]
        );
    }
}

#[test]
fn golden_field_evidence_matches() {
    let fx = fixtures();
    for case in fx["evidence"].as_array().expect("evidence array") {
        let r = record(&case["record"]);
        assert_eq!(
            schema::format_field_evidence(&r),
            case["text"].as_str().unwrap(),
            "field evidence mismatch for {}",
            case["record"]
        );
    }
}

#[test]
fn golden_filters_match() {
    let fx = fixtures();
    for case in fx["filters"].as_array().expect("filters array") {
        let mut r: Record = serde_json::Map::new();
        r.insert("country_raw".into(), case["country_raw"].clone());
        r.insert("website_url".into(), case["website_url"].clone());
        filters::apply(&mut r);
        assert_eq!(
            r["country"], case["country"],
            "country mismatch for {}",
            case["country_raw"]
        );
        assert_eq!(
            r["website_url"], case["website_url"],
            "website_url mismatch for {}",
            case["country_raw"]
        );
        assert_eq!(
            r["has_website"], case["has_website"],
            "has_website mismatch for {}",
            case["country_raw"]
        );
        assert_eq!(
            r["is_lead"], case["is_lead"],
            "is_lead mismatch for {}",
            case["country_raw"]
        );
        assert_eq!(
            r["skip_reason"], case["skip_reason"],
            "skip_reason mismatch for {}",
            case["country_raw"]
        );
    }
}

#[test]
fn golden_phonemail_matches() {
    let fx = fixtures();
    for case in fx["phonemail"]["emails"].as_array().expect("emails array") {
        let value = case["value"].as_str().unwrap();
        assert_eq!(
            phonemail::is_rejectable_email(value),
            case["rejectable"].as_bool().unwrap(),
            "is_rejectable_email mismatch for {value}"
        );
    }
    for case in fx["phonemail"]["phones"].as_array().expect("phones array") {
        let value = case["value"].as_str().unwrap();
        assert_eq!(
            phonemail::is_filler_phone(value),
            case["filler"].as_bool().unwrap(),
            "is_filler_phone mismatch for {value}"
        );
    }
}
