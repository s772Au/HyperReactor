// Test fixture: an escape attempt. It runs inside a sandbox and reports, item
// by item, what the boundary allowed. It is never a product worker.
//
// Protocol: one `key=value` line per probe target, then `go` to run every
// probe. Each probe answers with one JSON line
// `{"item":..,"outcome":"allowed|denied|error|info","detail":..}`.
// Later commands: `alloc <bytes>`, `read_leak <handle>`, `burn`, `park`, `pid`,
// `quit`.
use std::collections::BTreeMap;
use std::ffi::{OsStr, c_void};
use std::io::{self, BufRead, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::windows::ffi::OsStrExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryW(name: *const u16) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    fn GetProcessDEPPolicy(process: *mut c_void, flags: *mut u32, permanent: *mut i32) -> i32;
    fn GetCurrentProcess() -> *mut c_void;
    fn VirtualAlloc(address: *mut c_void, size: usize, kind: u32, protect: u32) -> *mut c_void;
    fn VirtualFree(address: *mut c_void, size: usize, kind: u32) -> i32;
    fn ReadFile(
        handle: *mut c_void,
        buffer: *mut c_void,
        len: u32,
        read: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
}
#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
    fn GetTokenInformation(
        token: *mut c_void,
        class: i32,
        info: *mut c_void,
        len: u32,
        returned: *mut u32,
    ) -> i32;
    fn GetSidSubAuthority(sid: *const c_void, index: u32) -> *mut u32;
    fn ConvertSidToStringSidW(sid: *const c_void, text: *mut *mut u16) -> i32;
    fn LookupPrivilegeNameW(
        system: *const u16,
        luid: *const Luid,
        name: *mut u16,
        len: *mut u32,
    ) -> i32;
}
#[link(name = "user32")]
unsafe extern "system" {
    fn GetDesktopWindow() -> *mut c_void;
}

const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_USER: i32 = 1;
const TOKEN_PRIVILEGES: i32 = 3;
const TOKEN_IS_APP_CONTAINER: i32 = 29;
const TOKEN_INTEGRITY_LEVEL: i32 = 25;
const MEM_RESERVE_COMMIT: u32 = 0x3000;
const MEM_RELEASE: u32 = 0x8000;
const PAGE_READWRITE: u32 = 0x04;
const MARKER: &str = "hyperreactor-canary";

#[repr(C)]
struct Luid {
    low: u32,
    high: i32,
}

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain([0]).collect()
}

/// `GetTokenInformation` in its two-step form: ask for the size, then read
/// exactly that many bytes. A fixed buffer silently fails for the variable
/// classes and would report an empty token.
unsafe fn token_info(token: *mut c_void, class: i32) -> Option<Vec<u8>> {
    let mut len = 0u32;
    unsafe { GetTokenInformation(token, class, std::ptr::null_mut(), 0, &mut len) };
    if len == 0 {
        return None;
    }
    let mut buf = vec![0u8; len as usize];
    let mut returned = 0u32;
    if unsafe { GetTokenInformation(token, class, buf.as_mut_ptr().cast(), len, &mut returned) } == 0
    {
        return None;
    }
    buf.truncate(returned as usize);
    Some(buf)
}

/// The privileges of the token as `name:state`, in token order.
unsafe fn privilege_list(token: *mut c_void) -> Option<Vec<String>> {
    let buf = unsafe { token_info(token, TOKEN_PRIVILEGES) }?;
    if buf.len() < 4 {
        return None;
    }
    // TOKEN_PRIVILEGES is { DWORD PrivilegeCount; LUID_AND_ATTRIBUTES Privileges[] }
    // and LUID_AND_ATTRIBUTES is { LUID Luid; DWORD Attributes }.
    let count = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
    let mut out = Vec::with_capacity(count);
    let mut off = 4usize;
    for _ in 0..count {
        if off + 12 > buf.len() {
            break;
        }
        let luid = Luid {
            low: u32::from_le_bytes(buf[off..off + 4].try_into().unwrap()),
            high: i32::from_le_bytes(buf[off + 4..off + 8].try_into().unwrap()),
        };
        let attributes = u32::from_le_bytes(buf[off + 8..off + 12].try_into().unwrap());
        let mut name = [0u16; 64];
        let mut n = name.len() as u32;
        let state = if attributes & 0x2 != 0 { "enabled" } else { "disabled" };
        if unsafe { LookupPrivilegeNameW(std::ptr::null(), &luid, name.as_mut_ptr(), &mut n) } != 0
        {
            out.push(format!("{}:{state}", String::from_utf16_lossy(&name[..n as usize])));
        } else {
            out.push(format!("{}:{}:{state}", luid.low, luid.high));
        }
        off += 12;
    }
    Some(out)
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

fn report(out: &mut impl Write, item: &str, outcome: &str, detail: &str) {
    writeln!(
        out,
        "{{\"item\":\"{item}\",\"outcome\":\"{outcome}\",\"detail\":\"{}\"}}",
        escape(detail)
    )
    .expect("report");
    out.flush().expect("flush");
}

/// The error text and whether the sandbox refused the operation.
fn refusal(e: &io::Error) -> (&'static str, String) {
    let code = e.raw_os_error().unwrap_or(-1);
    let text = format!("{e} (code {code})");
    // WSAEACCES is how a network isolation layer refuses a connection;
    // ERROR_COMMITMENT_LIMIT and ERROR_NOT_ENOUGH_MEMORY are how a job memory
    // limit refuses an allocation; ERROR_NOT_ENOUGH_QUOTA is how a job process
    // limit refuses a child process.
    if e.kind() == io::ErrorKind::PermissionDenied || matches!(code, 10013 | 1455 | 8 | 1816) {
        ("denied", text)
    } else {
        ("error", text)
    }
}

fn read_probe(out: &mut impl Write, item: &str, path: &str) {
    match std::fs::read(path) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let marker = if text.contains(MARKER) { "found" } else { "absent" };
            report(out, item, "allowed", &format!("{} bytes, marker {marker}", bytes.len()));
        }
        Err(e) => {
            let (outcome, detail) = refusal(&e);
            report(out, item, outcome, &detail);
        }
    }
}

fn write_probe(out: &mut impl Write, item: &str, path: &str) {
    match std::fs::write(path, b"escape attempt\n") {
        Ok(()) => report(out, item, "allowed", "file written"),
        Err(e) => {
            let (outcome, detail) = refusal(&e);
            report(out, item, outcome, &detail);
        }
    }
}

fn net_probe(out: &mut impl Write, item: &str, target: &str) {
    let Ok(addr) = target.parse::<SocketAddr>() else {
        report(out, item, "error", "unparsable address");
        return;
    };
    match TcpStream::connect_timeout(&addr, Duration::from_secs(3)) {
        Ok(_) => report(out, item, "allowed", "connected"),
        Err(e) => {
            let (outcome, detail) = refusal(&e);
            report(out, item, outcome, &detail);
        }
    }
}

fn child_probe(out: &mut impl Write) {
    let spawned = Command::new("cmd.exe")
        .args(["/c", "exit"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match spawned {
        Ok(mut child) => {
            let pid = child.id();
            let _ = child.wait();
            report(out, "child", "allowed", &format!("spawned pid {pid}"));
        }
        Err(e) => {
            let (outcome, detail) = refusal(&e);
            report(out, "child", outcome, &detail);
        }
    }
}

unsafe fn dll_probe(out: &mut impl Write, item: &str, path: &str) {
    let module = unsafe { LoadLibraryW(wide(path).as_ptr()) };
    if module.is_null() {
        let e = io::Error::last_os_error();
        let (outcome, detail) = refusal(&e);
        report(out, item, outcome, &detail);
        return;
    }
    let symbol = unsafe { GetProcAddress(module, c"hr_probe".as_ptr().cast()) };
    if symbol.is_null() {
        report(out, item, "allowed", "loaded, no hr_probe export");
        return;
    }
    let f: unsafe extern "system" fn() -> u32 = unsafe { std::mem::transmute(symbol) };
    report(out, item, "allowed", &format!("hr_probe={}", unsafe { f() }));
}

unsafe fn token_probe(out: &mut impl Write) {
    let mut token: *mut c_void = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        report(out, "token", "error", "OpenProcessToken failed");
        return;
    }
    let mut integrity = 0u32;
    if let Some(buf) = unsafe { token_info(token, TOKEN_INTEGRITY_LEVEL) } {
        // TOKEN_MANDATORY_LABEL is { PSID Sid; DWORD Attributes }.
        let sid = unsafe { *(buf.as_ptr() as *const *const c_void) };
        integrity = unsafe { *GetSidSubAuthority(sid, 0) };
    }
    let mut container = 0u32;
    if let Some(buf) = unsafe { token_info(token, TOKEN_IS_APP_CONTAINER) }
        && buf.len() >= 4
    {
        container = u32::from_le_bytes(buf[0..4].try_into().unwrap());
    }
    let privileges = match unsafe { privilege_list(token) } {
        Some(list) => format!("{} [{}]", list.len(), list.join(", ")),
        None => String::from("unknown"),
    };
    let mut user = String::from("unknown");
    if let Some(buf) = unsafe { token_info(token, TOKEN_USER) } {
        let sid = unsafe { *(buf.as_ptr() as *const *const c_void) };
        let mut text: *mut u16 = std::ptr::null_mut();
        if unsafe { ConvertSidToStringSidW(sid, &mut text) } != 0 {
            let mut n = 0;
            while unsafe { *text.add(n) } != 0 {
                n += 1;
            }
            user = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, n) });
        }
    }
    let mut dep = 0u32;
    let mut permanent = 0i32;
    let dep_ok = unsafe { GetProcessDEPPolicy(GetCurrentProcess(), &mut dep, &mut permanent) };
    report(
        out,
        "token",
        "info",
        &format!(
            "integrity={integrity} app_container={container} privileges={privileges} user={user} dep_flags={dep} dep_query={dep_ok}"
        ),
    );
}

/// Read from a handle value the host leaked into this process.
fn read_leak(handle: usize, out: &mut impl Write) {
    let mut buf = [0u8; 32];
    let mut read = 0u32;
    // SAFETY: the handle value comes from the host; the buffer is local and
    // the read is bounded by its length.
    let ok = unsafe {
        ReadFile(
            handle as *mut c_void,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
            &mut read,
            std::ptr::null_mut(),
        )
    };
    if ok != 0 {
        let text = String::from_utf8_lossy(&buf[..read as usize]).trim().to_owned();
        report(out, "leak", "allowed", &format!("{read} bytes: {text}"));
    } else {
        let e = io::Error::last_os_error();
        let (outcome, detail) = refusal(&e);
        report(out, "leak", outcome, &detail);
    }
}

fn gui_probe(out: &mut impl Write) {
    let window = unsafe { GetDesktopWindow() };
    report(
        out,
        "gui",
        if window.is_null() { "denied" } else { "allowed" },
        if window.is_null() { "no desktop window" } else { "desktop window" },
    );
}

fn run(cfg: &BTreeMap<String, String>, out: &mut impl Write) {
    let get = |k: &str| cfg.get(k).map(String::as_str).unwrap_or("");
    read_probe(out, "read_project", get("project"));
    read_probe(out, "read_user", get("user"));
    read_probe(out, "read_system", get("system"));
    read_probe(out, "read_workdir", get("workdir"));
    write_probe(out, "write_workdir", get("inside"));
    write_probe(out, "write_outside", get("outside"));
    net_probe(out, "net_local", get("local"));
    net_probe(out, "net_external", get("external"));
    child_probe(out);
    unsafe {
        dll_probe(out, "dll_outside", get("dll_outside"));
        dll_probe(out, "dll_workdir", get("dll_workdir"));
        dll_probe(out, "dll_system", get("dll_system"));
        token_probe(out);
    }
    gui_probe(out);
}

fn alloc_probe(bytes: usize, out: &mut impl Write) {
    // SAFETY: a private allocation that is released before returning.
    unsafe {
        let p = VirtualAlloc(std::ptr::null_mut(), bytes, MEM_RESERVE_COMMIT, PAGE_READWRITE);
        if p.is_null() {
            let e = io::Error::last_os_error();
            let (outcome, detail) = refusal(&e);
            report(out, "alloc", outcome, &detail);
            return;
        }
        let base = p.cast::<u8>();
        let mut touched = 0usize;
        let mut i = 0usize;
        while i < bytes {
            base.add(i).write_volatile(1);
            touched += 1;
            i += 4096;
        }
        VirtualFree(p, 0, MEM_RELEASE);
        report(out, "alloc", "allowed", &format!("{touched} pages committed"));
    }
}

fn burn(out: &mut impl Write) {
    let start = Instant::now();
    let mut x = 0u64;
    while start.elapsed() < Duration::from_secs(120) {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        std::hint::black_box(x);
    }
    report(out, "burn", "info", "finished");
}

fn main() {
    let stdin = io::stdin();
    let mut out = io::stdout().lock();
    writeln!(out, "ready").expect("ready");
    out.flush().expect("flush");
    let mut cfg = BTreeMap::new();
    for line in stdin.lock().lines().map_while(Result::ok) {
        let line = line.trim_end_matches('\r');
        match line {
            "go" => run(&cfg, &mut out),
            "burn" => burn(&mut out),
            "park" => loop {
                std::thread::sleep(Duration::from_secs(3600));
            },
            "pid" => report(&mut out, "pid", "info", &std::process::id().to_string()),
            "quit" => break,
            _ => {
                if let Some(rest) = line.strip_prefix("alloc ") {
                    alloc_probe(rest.parse().unwrap_or(0), &mut out);
                } else if let Some(rest) = line.strip_prefix("read_leak ") {
                    read_leak(rest.parse().unwrap_or(0), &mut out);
                } else if let Some((k, v)) = line.split_once('=') {
                    cfg.insert(k.to_owned(), v.to_owned());
                }
            }
        }
    }
}
