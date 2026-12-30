use super::{command_line, environment, isolated_environment, plain_wide_path};
use std::{ffi::OsStr, path::Path};

fn text(line: &[u16]) -> String {
    let end = line.iter().position(|c| *c == 0).unwrap_or(line.len());
    String::from_utf16_lossy(&line[..end])
}

fn entries(block: &[u16]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut start = 0;
    while let Some(end) = block[start..].iter().position(|c| *c == 0) {
        if end == 0 {
            break;
        }
        let entry = String::from_utf16_lossy(&block[start..start + end]);
        if let Some((key, value)) = entry.split_once('=') {
            out.push((key.to_owned(), value.to_owned()));
        }
        start += end + 1;
    }
    out
}

#[test]
fn compiler_command_line_uses_plain_program_source_and_output() {
    let staging = Path::new(r"\\?\C:\Users\runner\AppData\Local\Temp\hrt-pin-1\tmp-10000");
    let line = command_line(
        OsStr::new(r"\\?\C:\Tools\rustc.exe"),
        &["--edition=2024"],
        &staging.join("main.rs"),
        &staging.join("worker.exe"),
    );
    assert_eq!(
        text(&line),
        r"C:\Tools\rustc.exe --edition=2024 C:\Users\runner\AppData\Local\Temp\hrt-pin-1\tmp-10000\main.rs -o C:\Users\runner\AppData\Local\Temp\hrt-pin-1\tmp-10000\worker.exe"
    );
}

#[test]
fn child_process_application_and_cwd_parameters_are_plain() {
    let encoded = plain_wide_path(Path::new(r"\\?\C:\Program Files\rustc.exe"));
    assert_eq!(
        String::from_utf16(&encoded[..encoded.len() - 1]).unwrap(),
        r"C:\Program Files\rustc.exe"
    );
}

#[test]
fn compiler_environment_temp_variables_use_the_plain_staging_path() {
    let staging = Path::new(r"\\?\C:\Users\runner\AppData\Local\Temp\hrt-pin-1\tmp-10000");
    let plain = r"C:\Users\runner\AppData\Local\Temp\hrt-pin-1\tmp-10000";
    for block in [environment(staging), isolated_environment(staging)] {
        let env = entries(&block);
        for name in ["TEMP", "TMP", "TMPDIR"] {
            let value = env
                .iter()
                .find(|(key, _)| key.as_str() == name)
                .map(|(_, value)| value.as_str());
            assert_eq!(value, Some(plain), "{name}");
        }
        for (key, value) in &env {
            if ["TEMP", "TMP", "TMPDIR"].contains(&key.as_str()) {
                assert!(!value.contains(r"\\?\"), "{key}={value}");
            }
        }
    }
}
