//! Windows-only, read-only desktop fixture. The helper owns one hidden
//! window for its entire lifetime. No external window identifiers or input.
#[cfg(not(windows))]
fn main() {
    eprintln!("desktop_window requires Windows");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    use std::path::{Component, Path, Prefix};
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let (device, node) = match args.as_slice() {
        [node] => (false, Path::new(node)),
        [flag, node] if flag == "--device" => (true, Path::new(node)),
        _ => {
            eprintln!("usage: desktop_window [--device] <absolute path to node.exe>");
            std::process::exit(2);
        }
    };
    let local = |path: &Path| {
        path.is_absolute()
            && matches!(path.components().next(),
        Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    };
    if !local(node) {
        eprintln!("desktop_window: expected a local absolute path to node.exe");
        std::process::exit(2);
    }
    let node = match node.canonicalize() {
        Ok(node) => node,
        Err(error) => {
            eprintln!("desktop_window: cannot resolve {}: {error}", node.display());
            std::process::exit(2);
        }
    };
    if !(local(&node)
        && node.is_file()
        && node
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("node.exe")))
    {
        eprintln!(
            "desktop_window: expected a local absolute node.exe, got {}",
            node.display()
        );
        std::process::exit(2);
    }
    if device {
        fixture::serve(&node);
    } else {
        fixture::check(&node);
    }
}

#[cfg(windows)]
mod fixture {
    use hyperreactor_kernel::adapter::{
        ActOp, ActRequest, ActStatus, Device, DeviceMessage, DeviceRequest, ResponseBody,
        StdioAdapter,
    };
    use serde_json::{Value, json};
    use std::{
        io::{self, Write},
        os::windows::process::CommandExt,
        path::Path,
        process::{self, Command, Stdio},
        ptr::{null, null_mut},
        time::{Duration, Instant},
    };
    use windows_sys::{
        Win32::{
            Foundation::{HWND, POINT, RECT},
            System::Threading::GetCurrentThreadId,
        },
        core::w,
    };

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetThreadDpiAwarenessContext(context: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        fn CreateWindowExW(
            ex: u32,
            class: *const u16,
            title: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: HWND,
            menu: HWND,
            instance: HWND,
            param: *const std::ffi::c_void,
        ) -> HWND;
        fn DestroyWindow(window: HWND) -> i32;
        fn SetWindowPos(
            window: HWND,
            after: HWND,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            flags: u32,
        ) -> i32;
        fn GetWindowThreadProcessId(window: HWND, pid: *mut u32) -> u32;
        fn GetForegroundWindow() -> HWND;
        fn IsWindowVisible(window: HWND) -> i32;
        fn GetDpiForWindow(window: HWND) -> u32;
        fn GetClientRect(window: HWND, rect: *mut RECT) -> i32;
        fn ClientToScreen(window: HWND, point: *mut POINT) -> i32;
        fn ScreenToClient(window: HWND, point: *mut POINT) -> i32;
    }

    struct Window(HWND);

    impl Window {
        fn new() -> Self {
            const WS_EX_NOACTIVATE: u32 = 0x08000000;
            const WS_EX_TOOLWINDOW: u32 = 0x80;
            const WS_POPUP: u32 = 0x80000000;
            // SAFETY: the helper has one UI thread and exits after serving.
            // Use the system STATIC class with no parent, menu or custom data.
            unsafe {
                let per_monitor_v2 = (-4isize) as *mut std::ffi::c_void;
                assert!(
                    !SetThreadDpiAwarenessContext(per_monitor_v2).is_null(),
                    "per-monitor DPI v2"
                );
                let hwnd = CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    w!("STATIC"),
                    w!("Owned test surface"),
                    WS_POPUP,
                    -1024,
                    80,
                    961,
                    601,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    null(),
                );
                assert!(
                    !hwnd.is_null(),
                    "hidden window: {}",
                    io::Error::last_os_error()
                );
                Self(hwnd)
            }
        }

        fn owned(&self) -> bool {
            let mut pid = 0;
            // SAFETY: query only our own handle with a live PID buffer.
            unsafe {
                !self.0.is_null()
                    && GetWindowThreadProcessId(self.0, &mut pid) == GetCurrentThreadId()
                    && pid == process::id()
            }
        }

        fn sample(&self) -> Option<Value> {
            if !self.owned() {
                return None;
            }
            let mut rect = RECT::default();
            let mut origin = POINT::default();
            // SAFETY: all output buffers are live, and this thread exclusively
            // owns the window. Compare focus by handle only, never inspect another window.
            unsafe {
                if GetClientRect(self.0, &mut rect) == 0
                    || rect.right <= 0
                    || rect.bottom <= 0
                    || ClientToScreen(self.0, &mut origin) == 0
                {
                    return None;
                }
                let mut last = POINT {
                    x: rect.right - 1,
                    y: rect.bottom - 1,
                };
                if ClientToScreen(self.0, &mut last) == 0 {
                    return None;
                }
                let (last_x, last_y) = (last.x, last.y);
                if ScreenToClient(self.0, &mut last) == 0 {
                    return None;
                }
                if (last.x, last.y) != (rect.right - 1, rect.bottom - 1)
                    || origin.x.checked_add(last.x) != Some(last_x)
                    || origin.y.checked_add(last.y) != Some(last_y)
                {
                    return None;
                }
                let foreground = GetForegroundWindow() == self.0;
                let visible = IsWindowVisible(self.0) != 0;
                let dpi = GetDpiForWindow(self.0);
                if visible || foreground || dpi == 0 {
                    return None;
                }
                Some(json!({
                    "id":1, "visible":visible, "foreground":foreground, "dpi":dpi,
                    "x":origin.x, "y":origin.y, "width":rect.right, "height":rect.bottom,
                    "lastX":last_x, "lastY":last_y,
                }))
            }
        }

        fn destroy(&mut self) -> bool {
            if !self.owned() {
                return false;
            }
            // SAFETY: only the creator thread can destroy this owned window.
            // Clear our handle immediately so it cannot be used after recycling.
            let hwnd = std::mem::replace(&mut self.0, null_mut());
            unsafe { DestroyWindow(hwnd) != 0 }
        }

        fn forward(&self, pipe: &mut impl Write, request: &Value) -> bool {
            let sample = self.sample();
            writeln!(
                pipe,
                "{}",
                serde_json::to_string(&(&sample, request)).unwrap()
            )
            .unwrap();
            sample.is_some()
        }
    }

    impl Drop for Window {
        fn drop(&mut self) {
            self.destroy();
        }
    }

    fn observer(node: &Path) -> Command {
        let adapter = Path::new(env!("CARGO_MANIFEST_DIR")).join("../desktop/adapter.mjs");
        let mut command = Command::new(node);
        command
            .arg(adapter)
            .arg("--owned-fixture")
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .stdin(Stdio::piped());
        command
    }

    pub fn serve(node: &Path) {
        let window = Window::new();
        let mut child = observer(node).spawn().unwrap();
        let mut pipe = child.stdin.take().unwrap();
        for line in io::stdin().lines() {
            let request = serde_json::from_str::<Value>(&line.unwrap()).unwrap_or(Value::Null);
            if !window.forward(&mut pipe, &request) || request["type"] == "bye" {
                break;
            }
        }
        drop(pipe);
        assert!(child.wait().unwrap().success());
    }

    pub fn check(node: &Path) {
        let args = [std::ffi::OsStr::new("--device"), node.as_os_str()];
        let device = StdioAdapter::spawn(std::env::current_exe().unwrap(), &args, 0).unwrap();
        let caps = device.caps();
        assert_eq!(caps.device, "owned-window-observer");
        assert!(ActOp::ALL.iter().all(|&op| !caps.supports_op(op)));
        let request = |msg| {
            let ticket = device.send(msg, 0);
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                for item in device.poll() {
                    if let DeviceMessage::Response(reply) = item {
                        assert_eq!(reply.ticket, ticket);
                        return reply.body;
                    }
                }
                assert!(Instant::now() < deadline, "missing fixture receipt");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let ResponseBody::Scene(scene) = request(DeviceRequest::Scene) else {
            panic!("missing scene")
        };
        assert!(!scene.visible && !scene.foreground);
        let scale = scene.viewport.dpr;
        assert_eq!(scene.viewport.w, (961.0 / scale).ceil() as u32);
        assert_eq!(scene.viewport.h, (601.0 / scale).ceil() as u32);
        let hold = ActRequest::new(ActOp::HoldKey, scene.epoch).with_text("Shift");
        let ResponseBody::Act(reply) = request(DeviceRequest::Act(hold)) else {
            panic!("missing receipt")
        };
        assert_eq!(reply.status, ActStatus::Rejected);
        assert_eq!(reply.code.as_deref(), Some("unsupported_op"));
        println!(
            "owned window: hidden, origin (-1024,80), client 961x601, dpr={scale}, corner round trip verified, hold refused"
        );
        device.shutdown();
        check_lifecycle(node);
    }

    /// Local test only. No request handled by serve() can resize or destroy a window.
    fn check_lifecycle(node: &Path) {
        const SWP_NOMOVE: u32 = 2;
        const SWP_NOZORDER: u32 = 4;
        const SWP_NOACTIVATE: u32 = 16;
        let mut window = Window::new();
        let initial = window.sample().expect("owned hidden client");
        assert_eq!(initial["x"], -1024);
        assert_eq!(initial["y"], 80);
        let mut child = observer(node).stdout(Stdio::piped()).spawn().unwrap();
        let mut pipe = child.stdin.take().unwrap();
        assert!(window.forward(
            &mut pipe,
            &json!({
                "type":"hello", "id":1, "protocol":hyperreactor_kernel::adapter::PROTOCOL
            })
        ));
        assert!(window.forward(&mut pipe, &json!({"type":"scene","id":2})));
        assert!(window.owned());
        // SAFETY: only the test's private, hidden window. Preserve location,
        // z-order and activation, and never request visibility.
        unsafe {
            assert_ne!(
                SetWindowPos(
                    window.0,
                    null_mut(),
                    0,
                    0,
                    733,
                    411,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE
                ),
                0
            );
        }
        assert!(window.forward(
            &mut pipe,
            &json!({
                "type":"act", "id":3, "epoch":1, "op":"move", "at":{"x":1,"y":1}
            })
        ));
        assert!(window.forward(&mut pipe, &json!({"type":"scene","id":4})));
        assert!(window.destroy());
        assert!(!window.forward(&mut pipe, &json!({"type":"scene","id":5})));
        drop(pipe);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let replies: Vec<Value> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let [hello, first, resized, stale, current, lost, stop, missing] = &replies[..] else {
            panic!("unexpected fixture output: {replies:?}");
        };
        assert_eq!(hello["type"], "hello");
        assert_eq!(first["epoch"], 1);
        assert_eq!(resized["kind"], "scene");
        assert_eq!(resized["epoch"], 2);
        assert_eq!(stale["id"], 3);
        assert_eq!(stale["status"], "rejected");
        assert_eq!(stale["code"], "epoch_mismatch");
        assert_eq!(current["viewport"], resized["viewport"]);
        assert_eq!(current["epoch"], 2);
        assert_eq!(current["foreground"], false);
        assert_eq!(current["visible"], false);
        assert_ne!(current["viewport"], first["viewport"]);
        let scale = current["viewport"]["dpr"].as_f64().unwrap();
        assert_eq!(current["viewport"]["w"], (733.0 / scale).ceil() as u32);
        assert_eq!(current["viewport"]["h"], (411.0 / scale).ceil() as u32);
        assert_eq!(lost["kind"], "scene");
        assert_eq!(lost["epoch"], 3);
        assert!(lost.get("viewport").is_none());
        assert_eq!(stop["type"], "estop");
        assert_eq!(missing["id"], 5);
        assert_eq!(missing["error"]["code"], "target_detached");
        assert!(missing.get("viewport").is_none());
        println!(
            "owned window: resized to 733x411, stale move refused, destruction invalidated epoch 2 and stopped the adapter"
        );
    }
}
