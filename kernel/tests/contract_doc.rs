//! `docs/CONTRACT.md` is generated from the field registry.

use hyperreactor_kernel::contract::{
    ConfigEventKind, Status,
    docgen::render,
    field::FIELDS,
    state::{STATE_FIELDS, TriggerState},
};

const DOC_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/CONTRACT.md");

/// Split a table row on unescaped pipes.
fn cells(row: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut chars = row.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                chars.next();
                current.push('|');
            }
            '|' => {
                out.push(current.trim().to_string());
                current.clear();
            }
            _ => current.push(c),
        }
    }
    out.push(current.trim().to_string());
    // The leading and trailing pipes produce two empty ends.
    out.remove(0);
    out.pop();
    out
}

fn field_rows(doc: &str) -> Vec<&str> {
    doc.lines()
        .skip_while(|line| !line.starts_with("| 路径 |"))
        .skip(2)
        .take_while(|line| line.starts_with("| `"))
        .collect()
}

/// The `| `...` |` table rows that follow one section heading.
fn section_rows<'a>(doc: &'a str, heading: &str) -> Vec<&'a str> {
    let mut lines = doc.lines().skip_while(|line| *line != heading);
    assert_eq!(lines.next(), Some(heading), "missing section {heading}");
    lines
        .skip_while(|line| !line.starts_with("| `"))
        .take_while(|line| line.starts_with("| `"))
        .collect()
}

#[test]
fn contract_doc_is_current() {
    let rendered = render();
    if std::env::var_os("HR_CONTRACT_DOC_WRITE").is_some() {
        std::fs::write(DOC_PATH, &rendered).expect("writes docs/CONTRACT.md");
    }
    let on_disk = std::fs::read_to_string(DOC_PATH).expect("docs/CONTRACT.md exists");
    assert!(
        on_disk == rendered,
        "docs/CONTRACT.md differs from the registry; regenerate with HR_CONTRACT_DOC_WRITE=1"
    );
}

#[test]
fn the_document_is_plain_lf_text() {
    let doc = render();
    assert!(!doc.contains('\r'), "no carriage returns");
    assert!(doc.ends_with('\n'));
    assert!(doc.starts_with("# Trigger 契约字段表\n"));
    for heading in [
        "## 1. 字段表",
        "## 2. 列的含义",
        "## 3. 权限别名",
        "## 4. 增量语义",
        "## 5. 运行状态",
        "## 6. 变更事件",
    ] {
        assert!(doc.contains(heading), "missing {heading}");
    }
}

#[test]
fn every_row_has_a_source_of_an_allowed_kind() {
    let doc = render();
    let rows = field_rows(&doc);
    assert_eq!(rows.len(), FIELDS.len());
    for (row, spec) in rows.iter().zip(FIELDS) {
        let columns = cells(row);
        assert_eq!(columns.len(), 9, "{row}");
        assert_eq!(columns[0], format!("`{}`", spec.path));
        assert_eq!(columns[1], spec.ty.label());
        assert!(columns[2].starts_with(&format!("`{}`", spec.default.replace('|', "\\|"))), "{row}");
        assert_eq!(columns[3], spec.change.as_str());
        assert_eq!(columns[4], spec.budget.as_str());
        assert!(columns[5].starts_with("read"), "{row}");
        assert_eq!(columns[6], spec.doc);
        assert_eq!(columns[7], spec.rule);

        let source = &columns[8];
        let allowed = source.starts_with("用户原话 U")
            || source.starts_with("助手提议 A")
            || source.starts_with("助手提议 DESIGN.md:")
            || source.starts_with("早期提议 P")
            || source.starts_with("实现需要：");
        assert!(allowed, "{} has an unusable source cell: {source}", spec.path);
        assert_eq!(source, &spec.source.to_string(), "{}", spec.path);
    }
}

#[test]
fn the_document_lists_every_change_class_and_alias() {
    let doc = render();
    for class in ["immutable", "new_generation", "drain", "hot", "runtime"] {
        assert!(doc.contains(&format!("| {class} |")), "no row of class {class}");
    }
    for alias in ["text", "ms", "effort", "capture", "tools", "tg", "ctx", "fresh"] {
        assert!(doc.contains(&format!("| `{alias}` |")), "no alias {alias}");
    }
    assert!(doc.contains("| `text` | `input.blocks[*].text` | write |"));
    assert!(doc.contains("| `ms` | `source.period_ms` | write |"));
    assert!(doc.contains("| `effort` | `inference.effort` | write |"));
    assert!(doc.contains("| `capture` | `capture` | write |"));
    assert!(doc.contains("| `tools` | `input.tools` | write |"));
    assert!(doc.contains("| `tg` | `target` | write |"));
    assert!(doc.contains("| `ctx` | `context` | write |"));
    assert!(doc.contains("| `fresh` | `validity` | write |"));
}

#[test]
fn the_document_lists_every_runtime_state_field_and_status_variant() {
    let doc = render();
    let rows = section_rows(&doc, "## 5. 运行状态");
    assert_eq!(
        rows.len(),
        STATE_FIELDS.len(),
        "state table row count must match STATE_FIELDS: {rows:?}"
    );

    let serialized =
        serde_json::to_value(TriggerState::default()).expect("TriggerState serializes");
    let mut serialized_fields: Vec<&str> = serialized
        .as_object()
        .expect("TriggerState is a JSON object")
        .keys()
        .map(String::as_str)
        .collect();
    serialized_fields.sort_unstable();

    let mut documented = Vec::with_capacity(rows.len());
    for (row, spec) in rows.iter().zip(STATE_FIELDS) {
        let (name, ty, meaning) = *spec;
        let columns = cells(row);
        assert_eq!(columns.len(), 3, "{row}");
        assert_eq!(columns[0], format!("`{name}`"), "{row}");
        assert_eq!(columns[1], ty, "{row}");
        assert_eq!(columns[2], meaning, "{row}");
        documented.push(name);
    }
    documented.sort_unstable();
    assert_eq!(
        documented, serialized_fields,
        "STATE_FIELDS must cover every serialized TriggerState field exactly once"
    );

    // The status enum cell must list every Status variant exactly once.
    let status_row = rows
        .iter()
        .find(|row| row.starts_with("| `status` |"))
        .expect("status row");
    let status_columns = cells(status_row);
    assert_eq!(status_columns.len(), 3, "{status_row}");
    let status_cell = status_columns[1].as_str();
    let variants = status_cell
        .strip_prefix("enum(")
        .and_then(|inner| inner.strip_suffix(')'))
        .unwrap_or_else(|| panic!("status type lists variants: {status_cell}"));
    let mut documented_variants: Vec<&str> = variants.split('|').collect();
    documented_variants.sort_unstable();
    let mut expected_variants: Vec<&str> =
        Status::ALL.iter().map(|status| status.as_str()).collect();
    expected_variants.sort_unstable();
    assert_eq!(
        documented_variants, expected_variants,
        "status enum must list every Status variant exactly once"
    );
}

#[test]
fn the_document_lists_every_change_event_kind_and_meaning() {
    let doc = render();
    let rows = section_rows(&doc, "## 6. 变更事件");
    assert_eq!(
        rows.len(),
        ConfigEventKind::ALL.len(),
        "event table row count must match ConfigEventKind::ALL: {rows:?}"
    );

    let mut listed = Vec::with_capacity(rows.len());
    for row in &rows {
        let columns = cells(row);
        assert_eq!(columns.len(), 2, "{row}");
        let name = columns[0].trim_matches('`');
        assert!(!name.is_empty(), "empty event name in {row}");
        assert!(!columns[1].is_empty(), "empty meaning in {row}");
        listed.push(name.to_owned());
    }
    listed.sort();
    let mut expected: Vec<String> = ConfigEventKind::ALL
        .iter()
        .map(|kind| kind.as_str().to_owned())
        .collect();
    expected.sort();
    assert_eq!(
        listed, expected,
        "event table must list every ConfigEventKind exactly once"
    );
}
