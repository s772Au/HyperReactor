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
    for (i, line) in io::stdin().lock().lines().enumerate() {
        let line = line?;
        let mut fields = line.split_whitespace();
        let h = fields.next().unwrap().parse().unwrap();
        let ticket = fields.next().unwrap();
        let expected = fields.next().unwrap_or("123").parse::<u8>().unwrap();
        let len = 320 * 240 * 4;
        // The host provides a read-only mapping with exactly the requested pixels.
        unsafe {
            if i == 0 {
                assert!(MapViewOfFile(h, 2, 0, 0, len).is_null());
                assert!(MapViewOfFile(h, 4, 0, 0, len + 65536).is_null());
            }
            let p = MapViewOfFile(h, 4, 0, 0, len);
            assert!(!p.is_null());
            assert_eq!(p.cast::<u8>().read_volatile(), expected);
            if i == 0 {
                assert!(
                    std::slice::from_raw_parts(p.cast::<u8>(), len)
                        .iter()
                        .all(|&v| v == expected)
                );
            }
            assert_ne!(UnmapViewOfFile(p), 0);
            assert_ne!(CloseHandle(h), 0);
        }
        writeln!(out, "{ticket}")?;
        out.flush()?;
    }
    Ok(())
}
