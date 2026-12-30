use super::{Language, command, plain_win32_path};
use std::path::{Path, PathBuf};

fn plain(text: &str) -> PathBuf {
    plain_win32_path(Path::new(text))
}

#[test]
fn canonical_drive_paths_lose_only_the_extended_prefix() {
    assert_eq!(
        plain(r"\\?\C:\Users\runner\AppData\Local\Temp\hrt-pin-1\tmp-10000\main.rs"),
        PathBuf::from(r"C:\Users\runner\AppData\Local\Temp\hrt-pin-1\tmp-10000\main.rs")
    );
    assert_eq!(
        plain(r"\\?\c:\build\worker.exe"),
        PathBuf::from(r"c:\build\worker.exe")
    );
    assert_eq!(plain(r"\\?\C:\"), PathBuf::from(r"C:\"));
    assert_eq!(
        plain(r"\\?\C:\Users\测试\main.rs"),
        PathBuf::from(r"C:\Users\测试\main.rs")
    );
}

#[test]
fn canonical_unc_paths_keep_server_and_share() {
    assert_eq!(
        plain(r"\\?\UNC\server\share\dir\main.rs"),
        PathBuf::from(r"\\server\share\dir\main.rs")
    );
    assert_eq!(
        plain(r"\\?\UNC\server\share"),
        PathBuf::from(r"\\server\share")
    );
    assert_eq!(
        plain(r"\\?\UNC\server\share\"),
        PathBuf::from(r"\\server\share\")
    );
}

#[test]
fn non_verbatim_and_other_extended_forms_are_unchanged() {
    for text in [
        r"C:\Users\runner\main.rs",
        r"\\server\share\main.rs",
        r"\\.\C:\projection\main.rs",
        r"\\?\Volume{00000000-0000-0000-0000-000000000000}\main.rs",
        r"\\?\GLOBALROOT\Device\HarddiskVolume1\main.rs",
        r"relative\main.rs",
        r"\rooted\main.rs",
        "",
    ] {
        assert_eq!(plain(text), PathBuf::from(text), "{text:?} changed");
    }
}

#[test]
fn ambiguous_or_incomplete_extended_forms_are_unchanged() {
    for text in [
        r"\\?\C:",
        r"\\?\C:relative\main.rs",
        r"\\?\C:/relative/main.rs",
        r"\\?\1:\main.rs",
        r"\\?\CC:\main.rs",
        r"\\?\",
        r"\\?\unc\server\share\main.rs",
        r"\\?\UNC\",
        r"\\?\UNC\server",
        r"\\?\UNC\server\",
        r"\\?\UNC\server\\main.rs",
        r"\\?\UNC\\share\main.rs",
        r"//?/C:/main.rs",
    ] {
        assert_eq!(plain(text), PathBuf::from(text), "{text:?} changed");
    }
}

#[test]
fn async_compile_command_uses_plain_source_output_and_temp() {
    let staging = r"\\?\C:\Users\runner\AppData\Local\Temp\hrt-pin-1\tmp-10000";
    let plain_staging = r"C:\Users\runner\AppData\Local\Temp\hrt-pin-1\tmp-10000";
    let source = Path::new(staging).join("main.rs");
    let output = Path::new(staging).join("worker.exe");
    let cmd = command(Language::Rust, &source, &output, Path::new(staging));
    let args: Vec<String> = cmd
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let expected_source = format!(r"{plain_staging}\main.rs");
    let expected_output = format!(r"{plain_staging}\worker.exe");
    assert!(args.iter().any(|arg| arg == &expected_source), "{args:?}");
    assert!(args.iter().any(|arg| arg == &expected_output), "{args:?}");
    assert!(args.iter().all(|arg| !arg.contains(r"\\?\")), "{args:?}");
    let env: Vec<(String, String)> = cmd
        .get_envs()
        .filter_map(|(key, value)| {
            Some((
                key.to_string_lossy().into_owned(),
                value?.to_string_lossy().into_owned(),
            ))
        })
        .collect();
    for name in ["TEMP", "TMP", "TMPDIR"] {
        let value = env
            .iter()
            .find(|(key, _)| key.as_str() == name)
            .map(|(_, value)| value.as_str());
        assert_eq!(value, Some(plain_staging), "{name}");
    }
}
