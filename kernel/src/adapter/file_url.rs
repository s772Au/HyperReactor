use std::fmt::Write;
use std::path::Path;

/// Encode a local fixture or device page for the adapter's `--url` argument.
/// Callers resolve configuration-relative paths before converting them.
pub fn local_file_url(path: &Path) -> std::io::Result<String> {
    let absolute;
    let path = if path.is_absolute() {
        path
    } else {
        absolute = std::path::absolute(path)?;
        &absolute
    };
    #[cfg(unix)]
    let (prefix, bytes) = {
        use std::os::unix::ffi::OsStrExt;
        // The leading slash is part of the path. A backslash is a filename byte.
        ("file://", path.as_os_str().as_bytes())
    };
    #[cfg(not(unix))]
    let text = path.to_string_lossy().replace('\\', "/");
    #[cfg(not(unix))]
    let (prefix, bytes) = (
        "file:///",
        text.strip_prefix("//?/").unwrap_or(&text).as_bytes(),
    );

    let mut url = String::from(prefix);
    for &byte in bytes {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' | b':' => {
                url.push(byte as char)
            }
            other => write!(url, "%{other:02X}").expect("writing to a String"),
        }
    }
    Ok(url)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn local_file_url_resolves_a_relative_benchmark_fixture() {
        let relative = Path::new("browser/adapter-fixture.html");
        let absolute = std::env::current_dir().unwrap().join(relative);
        assert_eq!(
            local_file_url(relative).unwrap(),
            local_file_url(&absolute).unwrap()
        );
    }

    #[test]
    fn local_file_url_escapes_original_path_bytes_once() {
        let path = Path::new(OsStr::from_bytes(b"/tmp/a%20b #?\\\xff.html"));
        assert_eq!(
            local_file_url(path).unwrap(),
            "file:///tmp/a%2520b%20%23%3F%5C%FF.html"
        );
    }
}
