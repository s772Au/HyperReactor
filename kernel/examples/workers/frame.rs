use std::ffi::c_void;
use std::io::{self, BufRead, Write};
#[link(name = "kernel32")]
unsafe extern "system" {
    fn MapViewOfFile(h: usize, access: u32, high: u32, low: u32, len: usize) -> *const c_void;
    fn UnmapViewOfFile(p: *const c_void) -> i32;
    fn CloseHandle(h: usize) -> i32;
}
fn main() -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "ready")?;
    out.flush()?;
    let mut lines = io::stdin().lock().lines();
    let line = lines.next().unwrap()?;
    let mut fields = line.split_whitespace();
    let h = fields.next().unwrap().parse().unwrap();
    let len = fields.next().unwrap().parse().unwrap();
    let ticket = fields.next().unwrap();
    // Trusted host provides a duplicated mapping handle and exact view length.
    unsafe {
        assert!(MapViewOfFile(h, 2, 0, 0, len).is_null());
        let p = MapViewOfFile(h, 4, 0, 0, len);
        assert!(!p.is_null());
        assert_eq!(p.cast::<u8>().read_volatile(), 123);
        writeln!(out, "mapped")?;
        out.flush()?;
        assert_eq!(lines.next().unwrap()?, "release");
        assert!(
            std::slice::from_raw_parts(p.cast::<u8>(), len)
                .iter()
                .all(|&n| n == 123)
        );
        assert_ne!(UnmapViewOfFile(p), 0);
        assert_ne!(CloseHandle(h), 0);
    }
    writeln!(out, "{ticket}")?;
    out.flush()
}
