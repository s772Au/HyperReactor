// Appended to trusted Rust workers by Deployer after source validation.
// Raw Windows ABI. Only use the handle and dimensions from a host ROI1 line.
#[allow(dead_code)]
mod hrt_roi {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn MapViewOfFile(h: usize, access: u32, hi: u32, lo: u32, len: usize) -> *const u8;
        pub fn UnmapViewOfFile(p: *const u8) -> i32;
        pub fn CloseHandle(h: usize) -> i32;
    }
}
