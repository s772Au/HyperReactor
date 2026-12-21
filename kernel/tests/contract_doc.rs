//! `docs/CONTRACT.md` is generated from the field registry.

use hyperreactor_kernel::contract::docgen::render;
use hyperreactor_kernel::contract::field::FIELDS;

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
