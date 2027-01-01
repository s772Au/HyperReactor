// Native Windows desktop helper loaded by helper.ps1 through Windows PowerShell
// Add-Type. It owns the configured target window handle (never exposed on the
// Host wire), samples window state, injects real input with SendInput and
// captures the client area with GDI. Private commands arrive on stdin; replies
// and unsolicited state events leave on stdout as one JSON object per line.
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Drawing.Imaging;
using System.Globalization;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using System.Windows.Forms;

namespace NativeDesktop {

public static class Helper {
  // ------------------------------------------------------------ Win32 API
  [StructLayout(LayoutKind.Sequential)] struct RECT { public int Left, Top, Right, Bottom; }
  [StructLayout(LayoutKind.Sequential)] struct POINT { public int X, Y; }

  [StructLayout(LayoutKind.Sequential)] struct MOUSEINPUT {
    public int dx, dy;
    public uint mouseData, dwFlags, time;
    public IntPtr dwExtraInfo;
  }
  [StructLayout(LayoutKind.Sequential)] struct KEYBDINPUT {
    public ushort wVk, wScan;
    public uint dwFlags, time;
    public IntPtr dwExtraInfo;
  }
  [StructLayout(LayoutKind.Sequential)] struct HARDWAREINPUT {
    public uint uMsg;
    public ushort wParamL, wParamH;
  }
  [StructLayout(LayoutKind.Explicit)] struct INPUTUNION {
    [FieldOffset(0)] public MOUSEINPUT mi;
    [FieldOffset(0)] public KEYBDINPUT ki;
    [FieldOffset(0)] public HARDWAREINPUT hi;
  }
  [StructLayout(LayoutKind.Sequential)] struct INPUT {
    public uint type;
    public INPUTUNION u;
  }

  delegate bool EnumWindowsProc(IntPtr hwnd, IntPtr lParam);

  [DllImport("user32.dll", SetLastError = true)]
  static extern uint SendInput(uint nInputs, INPUT[] pInputs, int cbSize);
  [DllImport("user32.dll")]
  static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
  [DllImport("user32.dll")]
  static extern bool SetProcessDpiAwarenessContext(IntPtr context);
  [DllImport("user32.dll")]
  static extern uint GetDpiForWindow(IntPtr hwnd);
  [DllImport("user32.dll")]
  static extern uint GetDpiForSystem();
  [DllImport("user32.dll")]
  static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")]
  static extern bool SetForegroundWindow(IntPtr hwnd);
  [DllImport("user32.dll")]
  static extern bool BringWindowToTop(IntPtr hwnd);
  [DllImport("user32.dll")]
  static extern bool ShowWindow(IntPtr hwnd, int command);
  [DllImport("user32.dll")]
  static extern bool IsWindow(IntPtr hwnd);
  [DllImport("user32.dll")]
  static extern bool IsWindowVisible(IntPtr hwnd);
  [DllImport("user32.dll")]
  static extern bool IsIconic(IntPtr hwnd);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)]
  static extern int GetWindowText(IntPtr hwnd, StringBuilder text, int max);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)]
  static extern int GetWindowTextLength(IntPtr hwnd);
  [DllImport("user32.dll")]
  static extern bool GetClientRect(IntPtr hwnd, out RECT rect);
  [DllImport("user32.dll")]
  static extern bool ClientToScreen(IntPtr hwnd, ref POINT point);
  [DllImport("user32.dll")]
  static extern bool GetCursorPos(out POINT point);
  [DllImport("user32.dll")]
  static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")]
  static extern bool AttachThreadInput(uint attach, uint attachTo, bool on);
  [DllImport("user32.dll")]
  static extern bool SwitchToThisWindow(IntPtr hwnd, bool altTab);
  [DllImport("user32.dll")]
  static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
  [DllImport("user32.dll")]
  static extern int GetSystemMetrics(int index);
  [DllImport("user32.dll")]
  static extern bool EnumWindows(EnumWindowsProc callback, IntPtr lParam);
  [DllImport("kernel32.dll")]
  static extern uint GetCurrentThreadId();

  // --------------------------------------------------------------- state
  class TargetState {
    public bool exists;
    public bool visible;
    public bool foreground;
    public bool minimized;
    public string title = "";
    public int width;
    public int height;
    public int dpi;
    public int originX;
    public int originY;
  }

  class ReleaseResult {
    public List<string> released = new List<string>();
    public int failures = 0;
  }

  static readonly object inputLock = new object();
  static readonly object outputLock = new object();
  static readonly object logLock = new object();
  static readonly Stopwatch clock = Stopwatch.StartNew();

  static IntPtr targetHwnd = IntPtr.Zero;
  static IntPtr ownedHwndReady = IntPtr.Zero;
  static bool ownedMode = false;
  static Form targetForm = null;
  static Form distractorForm = null;
  static Thread uiThread = null;
  static ManualResetEvent uiReady = new ManualResetEvent(false);
  static volatile string uiError = null;
  static string ownedTitle = null;
  static string distractorTitle = null;
  static int distractorCenterX = 0, distractorCenterY = 0;
  static volatile bool distractorVisible = false;
  static string fixtureLogPath = null;
  static string fixtureTriggerPath = null;
  static StreamWriter fixtureLog = null;
  static bool triggerArmed = true;

  static TargetState lastState = null;
  static int generation = 1;
  static bool helperStopped = false;
  static volatile bool shuttingDown = false;
  static readonly HashSet<string> heldKeys = new HashSet<string>();
  static readonly HashSet<string> heldButtons = new HashSet<string>();
  static int initialCursorX = 0, initialCursorY = 0;
  static IntPtr initialForeground = IntPtr.Zero;
  static bool initialForegroundUsableAtStart = false;

  static readonly string[] KeyNames = new string[] {
    "A","B","C","D","E","F","G","H","I","J","K","L","M","N","O","P","Q","R","S","T","U","V","W","X","Y","Z",
    "0","1","2","3","4","5","6","7","8","9",
    "Backspace","Tab","Enter","Shift","Control","Alt","CapsLock","Escape","Space",
    "PageUp","PageDown","End","Home","Insert","Delete","Meta",
    "ArrowLeft","ArrowRight","ArrowUp","ArrowDown",
    "F1","F2","F3","F4","F5","F6","F7","F8","F9","F10","F11","F12"
  };

  // ----------------------------------------------------------- utilities
  static string B(bool value) { return value ? "true" : "false"; }

  static string JsonEscape(string value) {
    if (value == null) return "";
    StringBuilder sb = new StringBuilder(value.Length + 8);
    foreach (char c in value) {
      if (c == '"') sb.Append("\\\"");
      else if (c == '\\') sb.Append("\\\\");
      else if (c == '\n') sb.Append("\\n");
      else if (c == '\r') sb.Append("\\r");
      else if (c == '\t') sb.Append("\\t");
      else if (c < 0x20 || c > 0x7e) sb.Append("\\u").Append(((int)c).ToString("x4", CultureInfo.InvariantCulture));
      else sb.Append(c);
    }
    return sb.ToString();
  }

  static string Arr(List<string> items) {
    StringBuilder sb = new StringBuilder();
    sb.Append("[");
    for (int i = 0; i < items.Count; i++) {
      if (i > 0) sb.Append(",");
      sb.Append("\"").Append(JsonEscape(items[i])).Append("\"");
    }
    sb.Append("]");
    return sb.ToString();
  }

  static string StateJson(TargetState s) {
    if (s == null) return "null";
    StringBuilder sb = new StringBuilder();
    sb.Append("{\"exists\":").Append(B(s.exists));
    sb.Append(",\"visible\":").Append(B(s.visible));
    sb.Append(",\"foreground\":").Append(B(s.foreground));
    sb.Append(",\"minimized\":").Append(B(s.minimized));
    sb.Append(",\"title\":\"").Append(JsonEscape(s.title)).Append("\"");
    sb.Append(",\"width\":").Append(s.width.ToString(CultureInfo.InvariantCulture));
    sb.Append(",\"height\":").Append(s.height.ToString(CultureInfo.InvariantCulture));
    sb.Append(",\"dpi\":").Append(s.dpi.ToString(CultureInfo.InvariantCulture));
    sb.Append(",\"originX\":").Append(s.originX.ToString(CultureInfo.InvariantCulture));
    sb.Append(",\"originY\":").Append(s.originY.ToString(CultureInfo.InvariantCulture));
    sb.Append("}");
    return sb.ToString();
  }

  static List<string> SortedKeys() {
    List<string> keys = new List<string>(heldKeys);
    keys.Sort(StringComparer.Ordinal);
    return keys;
  }
  static List<string> SortedButtons() {
    List<string> buttons = new List<string>(heldButtons);
    buttons.Sort(StringComparer.Ordinal);
    return buttons;
  }
  static string HeldJsonLocked() {
    return "{\"keys\":" + Arr(SortedKeys()) + ",\"buttons\":" + Arr(SortedButtons()) + "}";
  }

  static void WriteLine(string line) {
    lock (outputLock) {
      try {
        Console.Out.WriteLine(line);
        Console.Out.Flush();
      } catch { }
    }
  }

  static void LogEvent(string json) {
    if (fixtureLog == null) return;
    lock (logLock) {
      if (fixtureLog == null) return;
      try { fixtureLog.WriteLine(json); fixtureLog.Flush(); } catch { }
    }
  }

  static string ReplyOk(int seq, string fields) {
    return "{\"type\":\"reply\",\"seq\":" + seq.ToString(CultureInfo.InvariantCulture) + ",\"ok\":true" + (fields != null && fields.Length > 0 ? "," + fields : "") + "}";
  }

  static string ReplyErr(int seq, string code, string message) {
    return "{\"type\":\"reply\",\"seq\":" + seq.ToString(CultureInfo.InvariantCulture) + ",\"ok\":false,\"code\":\"" + JsonEscape(code) + "\",\"message\":\"" + JsonEscape(message ?? code) + "\"}";
  }

  static string ReplyErrHeld(int seq, string code, string message) {
    return "{\"type\":\"reply\",\"seq\":" + seq.ToString(CultureInfo.InvariantCulture) + ",\"ok\":false,\"code\":\"" + JsonEscape(code) + "\",\"message\":\"" + JsonEscape(message ?? code) + "\",\"generation\":" + generation.ToString(CultureInfo.InvariantCulture) + ",\"held\":" + HeldJsonLocked() + "}";
  }

  static string WindowTitle(IntPtr hwnd) {
    int length = GetWindowTextLength(hwnd);
    if (length <= 0) return "";
    StringBuilder sb = new StringBuilder(length + 2);
    GetWindowText(hwnd, sb, sb.Capacity);
    return sb.ToString();
  }

  static bool StatesEqual(TargetState a, TargetState b) {
    if (a == null || b == null) return false;
    return a.exists == b.exists && a.visible == b.visible && a.foreground == b.foreground
      && a.minimized == b.minimized && a.title == b.title && a.width == b.width
      && a.height == b.height && a.dpi == b.dpi && a.originX == b.originX && a.originY == b.originY;
  }

  static string ChangeReason(TargetState before, TargetState after) {
    if (!after.exists) return "destroyed";
    if (before.exists != after.exists) return "appeared";
    if (before.foreground != after.foreground) return "foreground";
    if (before.visible != after.visible || before.minimized != after.minimized) return "visible";
    if (before.width != after.width || before.height != after.height
        || before.originX != after.originX || before.originY != after.originY
        || before.dpi != after.dpi) return "geometry";
    if (before.title != after.title) return "title";
    return "changed";
  }

  static TargetState CloneState(TargetState s) {
    TargetState copy = new TargetState();
    copy.exists = s.exists; copy.visible = s.visible; copy.foreground = s.foreground;
    copy.minimized = s.minimized; copy.title = s.title; copy.width = s.width;
    copy.height = s.height; copy.dpi = s.dpi; copy.originX = s.originX; copy.originY = s.originY;
    return copy;
  }

  static TargetState SampleTarget() {
    TargetState s = new TargetState();
    if (targetHwnd == IntPtr.Zero || !IsWindow(targetHwnd)) return s;
    s.exists = true;
    s.title = WindowTitle(targetHwnd);
    s.minimized = IsIconic(targetHwnd);
    bool rawVisible = IsWindowVisible(targetHwnd);
    RECT rect;
    bool gotRect = GetClientRect(targetHwnd, out rect);
    s.width = gotRect ? rect.Right - rect.Left : 0;
    s.height = gotRect ? rect.Bottom - rect.Top : 0;
    POINT origin = new POINT();
    ClientToScreen(targetHwnd, ref origin);
    s.originX = origin.X; s.originY = origin.Y;
    uint dpi = GetDpiForWindow(targetHwnd);
    s.dpi = (int)dpi;
    s.visible = rawVisible && !s.minimized && s.width > 0 && s.height > 0 && s.dpi > 0;
    s.foreground = s.visible && GetForegroundWindow() == targetHwnd;
    return s;
  }

  // Called with inputLock held. Emits a state event when anything observable
  // changed and lifts every held input through SendInput before reporting.
  static void ObserveLocked() {
    TargetState now = SampleTarget();
    if (lastState == null) { lastState = now; return; }
    if (StatesEqual(lastState, now)) return;
    string reason = ChangeReason(lastState, now);
    ReleaseResult result = ReleaseAllLocked();
    generation++;
    lastState = now;
    string line = "{\"type\":\"state\",\"generation\":" + generation.ToString(CultureInfo.InvariantCulture)
      + ",\"state\":" + StateJson(now) + ",\"released\":" + Arr(result.released)
      + ",\"held\":" + HeldJsonLocked()
      + ",\"reason\":\"" + reason + "\"}";
    WriteLine(line);
    LogEvent("{\"kind\":\"state\",\"t\":" + clock.ElapsedMilliseconds.ToString(CultureInfo.InvariantCulture)
      + ",\"generation\":" + generation.ToString(CultureInfo.InvariantCulture)
      + ",\"reason\":\"" + reason + "\",\"state\":" + StateJson(now)
      + ",\"released\":" + Arr(result.released) + ",\"held\":" + HeldJsonLocked() + "}");
  }

  // ------------------------------------------------------------- SendInput
  static bool SendOne(INPUT input, out int error) {
    INPUT[] inputs = new INPUT[] { input };
    uint sent = SendInput(1, inputs, Marshal.SizeOf(typeof(INPUT)));
    error = Marshal.GetLastWin32Error();
    return sent == 1;
  }

  static bool SendMouseMoveAbs(int x, int y, out int error) {
    error = 0;
    int vx = GetSystemMetrics(76), vy = GetSystemMetrics(77);
    int vw = GetSystemMetrics(78), vh = GetSystemMetrics(79);
    if (vw <= 1 || vh <= 1) return false;
    int nx = (int)Math.Round((double)(x - vx) * 65535.0 / (double)(vw - 1));
    int ny = (int)Math.Round((double)(y - vy) * 65535.0 / (double)(vh - 1));
    if (nx < 0) nx = 0; if (nx > 65535) nx = 65535;
    if (ny < 0) ny = 0; if (ny > 65535) ny = 65535;
    MOUSEINPUT mi = new MOUSEINPUT();
    mi.dx = nx; mi.dy = ny; mi.dwFlags = 0x0001u | 0x8000u | 0x4000u;
    INPUT input = new INPUT();
    input.type = 0;
    input.u.mi = mi;
    return SendOne(input, out error);
  }

  static bool IsExtendedKey(ushort vk) {
    return (vk >= 0x21 && vk <= 0x2E) || vk == 0x5B;
  }

  static ushort VkFor(string key) {
    if (key == null) return 0;
    if (key.Length == 1) {
      char c = key[0];
      if (c >= 'A' && c <= 'Z') return (ushort)c;
      if (c >= '0' && c <= '9') return (ushort)c;
    }
    switch (key) {
      case "Backspace": return 0x08;
      case "Tab": return 0x09;
      case "Enter": return 0x0D;
      case "Shift": return 0x10;
      case "Control": return 0x11;
      case "Alt": return 0x12;
      case "CapsLock": return 0x14;
      case "Escape": return 0x1B;
      case "Space": return 0x20;
      case "PageUp": return 0x21;
      case "PageDown": return 0x22;
      case "End": return 0x23;
      case "Home": return 0x24;
      case "ArrowLeft": return 0x25;
      case "ArrowUp": return 0x26;
      case "ArrowRight": return 0x27;
      case "ArrowDown": return 0x28;
      case "Insert": return 0x2D;
      case "Delete": return 0x2E;
      case "Meta": return 0x5B;
    }
    if (key.Length >= 2 && key.Length <= 3 && key[0] == 'F') {
      int n;
      if (int.TryParse(key.Substring(1), NumberStyles.None, CultureInfo.InvariantCulture, out n) && n >= 1 && n <= 12) {
        return (ushort)(0x6F + n);
      }
    }
    return 0;
  }

  static bool ValidKeyName(string key) {
    return key != null && Array.IndexOf(KeyNames, key) >= 0;
  }

  static bool SendKeyEvent(ushort vk, bool up, out int error) {
    error = 0;
    uint flags = up ? 0x0002u : 0u;
    if (IsExtendedKey(vk)) flags |= 0x0001u;
    KEYBDINPUT ki = new KEYBDINPUT();
    ki.wVk = vk; ki.wScan = 0; ki.dwFlags = flags; ki.time = 0; ki.dwExtraInfo = IntPtr.Zero;
    INPUT input = new INPUT();
    input.type = 1;
    input.u.ki = ki;
    return SendOne(input, out error);
  }

  static bool ButtonFlags(string button, bool down, out uint flags) {
    flags = 0;
    if (button == "left") flags = down ? 0x0002u : 0x0004u;
    else if (button == "right") flags = down ? 0x0008u : 0x0010u;
    else if (button == "middle") flags = down ? 0x0020u : 0x0040u;
    else return false;
    return true;
  }

  static bool SendButtonEvent(string button, bool down, out int error) {
    error = 0;
    uint flags;
    if (!ButtonFlags(button, down, out flags)) return false;
    MOUSEINPUT mi = new MOUSEINPUT();
    mi.dwFlags = flags;
    INPUT input = new INPUT();
    input.type = 0;
    input.u.mi = mi;
    return SendOne(input, out error);
  }

  static bool SendWheelEvent(bool horizontal, int delta, out int error) {
    error = 0;
    MOUSEINPUT mi = new MOUSEINPUT();
    mi.mouseData = unchecked((uint)delta);
    mi.dwFlags = horizontal ? 0x1000u : 0x0800u;
    INPUT input = new INPUT();
    input.type = 0;
    input.u.mi = mi;
    return SendOne(input, out error);
  }

  // Lift the selected keys then buttons. Caller holds inputLock. An item is
  // removed from the held set and reported only after SendInput accepted its
  // up event; failures stay held for a later release attempt.
  static ReleaseResult ReleaseSelectedLocked(List<string> keys, List<string> buttons) {
    ReleaseResult result = new ReleaseResult();
    if (keys != null) {
      foreach (string key in keys) {
        if (!heldKeys.Contains(key)) continue;
        ushort vk = VkFor(key);
        if (vk == 0) continue;
        int err;
        if (SendKeyEvent(vk, true, out err)) {
          heldKeys.Remove(key);
          result.released.Add("key:" + key);
        } else {
          result.failures++;
        }
      }
    }
    if (buttons != null) {
      foreach (string button in buttons) {
        if (!heldButtons.Contains(button)) continue;
        int err;
        if (SendButtonEvent(button, false, out err)) {
          heldButtons.Remove(button);
          result.released.Add("button:" + button);
        } else {
          result.failures++;
        }
      }
    }
    return result;
  }

  static ReleaseResult ReleaseAllLocked() {
    return ReleaseSelectedLocked(SortedKeys(), SortedButtons());
  }

  static string GateLocked(int epoch) {
    ObserveLocked();
    if (helperStopped) return "estop";
    if (!lastState.exists) return "target_detached";
    if (!lastState.visible) return "target_hidden";
    if (!lastState.foreground) return "not_foreground";
    if (epoch != generation) return "epoch_mismatch";
    return null;
  }

  // --------------------------------------------------------- foreground
  static bool ForceForeground(IntPtr hwnd) {
    if (hwnd == IntPtr.Zero || !IsWindow(hwnd)) return false;
    if (GetForegroundWindow() == hwnd) return true;
    try {
      if (IsIconic(hwnd)) ShowWindow(hwnd, 9);
      else ShowWindow(hwnd, 5);
      IntPtr fg = GetForegroundWindow();
      uint fgPid = 0;
      uint fgThread = fg == IntPtr.Zero ? 0u : GetWindowThreadProcessId(fg, out fgPid);
      uint curThread = GetCurrentThreadId();
      bool attached = false;
      if (fgThread != 0 && fgThread != curThread) attached = AttachThreadInput(curThread, fgThread, true);
      BringWindowToTop(hwnd);
      SetForegroundWindow(hwnd);
      if (attached) AttachThreadInput(curThread, fgThread, false);
      for (int i = 0; i < 12 && GetForegroundWindow() != hwnd; i++) {
        Thread.Sleep(20);
        SetForegroundWindow(hwnd);
      }
      if (GetForegroundWindow() != hwnd) {
        try { SwitchToThisWindow(hwnd, true); } catch { }
        Thread.Sleep(30);
      }
    } catch { }
    return GetForegroundWindow() == hwnd;
  }

  static bool RestoreForegroundBestEffort(IntPtr hwnd) {
    if (hwnd == IntPtr.Zero || !IsWindow(hwnd) || !IsWindowVisible(hwnd)) return false;
    for (int attempt = 0; attempt < 8; attempt++) {
      if (GetForegroundWindow() == hwnd) return true;
      IntPtr fg = GetForegroundWindow();
      uint fgPid = 0;
      uint fgThread = fg == IntPtr.Zero ? 0u : GetWindowThreadProcessId(fg, out fgPid);
      uint curThread = GetCurrentThreadId();
      bool attached = fgThread != 0 && fgThread != curThread && AttachThreadInput(curThread, fgThread, true);
      SetForegroundWindow(hwnd);
      if (attached) AttachThreadInput(curThread, fgThread, false);
      Thread.Sleep(25);
    }
    if (GetForegroundWindow() != hwnd) {
      try { SwitchToThisWindow(hwnd, true); } catch { }
      Thread.Sleep(30);
    }
    return GetForegroundWindow() == hwnd;
  }

  // ---------------------------------------------------------- fixture UI
  static void FixtureLogMouse(string eventName, MouseEventArgs e) {
    string button = e.Button == MouseButtons.Left ? "left" : (e.Button == MouseButtons.Right ? "right" : (e.Button == MouseButtons.Middle ? "middle" : e.Button.ToString().ToLowerInvariant()));
    LogEvent("{\"kind\":\"fixture\",\"event\":\"" + eventName + "\",\"t\":" + clock.ElapsedMilliseconds.ToString(CultureInfo.InvariantCulture)
      + ",\"x\":" + e.X.ToString(CultureInfo.InvariantCulture) + ",\"y\":" + e.Y.ToString(CultureInfo.InvariantCulture)
      + ",\"button\":\"" + button + "\",\"clicks\":" + e.Clicks.ToString(CultureInfo.InvariantCulture) + "}");
  }

  static void FixtureLogKey(string eventName, KeyEventArgs e) {
    LogEvent("{\"kind\":\"fixture\",\"event\":\"" + eventName + "\",\"t\":" + clock.ElapsedMilliseconds.ToString(CultureInfo.InvariantCulture)
      + ",\"keyValue\":" + e.KeyValue.ToString(CultureInfo.InvariantCulture)
      + ",\"keyCode\":\"" + JsonEscape(e.KeyCode.ToString()) + "\""
      + ",\"shift\":" + B(e.Shift) + ",\"control\":" + B(e.Control) + ",\"alt\":" + B(e.Alt) + "}");
  }

  static void StartOwnedFixture() {
    uiThread = new Thread(delegate() {
      try {
        SetThreadDpiAwarenessContext(new IntPtr(-4));
        targetForm = new Form();
        targetForm.Text = ownedTitle;
        targetForm.FormBorderStyle = FormBorderStyle.None;
        targetForm.StartPosition = FormStartPosition.Manual;
        targetForm.AutoScaleMode = AutoScaleMode.None;
        targetForm.ClientSize = new Size(880, 520);
        Rectangle work = Screen.PrimaryScreen.WorkingArea;
        int tx = work.Left + Math.Max(20, (work.Width - 880) / 2);
        int ty = work.Top + Math.Max(20, (work.Height - 520) / 2 - 80);
        targetForm.Location = new Point(tx, ty);
        targetForm.BackColor = Color.FromArgb(30, 90, 150);
        targetForm.KeyPreview = true;
        targetForm.MouseMove += new MouseEventHandler(delegate(object s, MouseEventArgs e) { FixtureLogMouse("mousemove", e); });
        targetForm.MouseDown += new MouseEventHandler(delegate(object s, MouseEventArgs e) { FixtureLogMouse("mousedown", e); });
        targetForm.MouseUp += new MouseEventHandler(delegate(object s, MouseEventArgs e) { FixtureLogMouse("mouseup", e); });
        targetForm.KeyDown += new KeyEventHandler(delegate(object s, KeyEventArgs e) { FixtureLogKey("keydown", e); });
        targetForm.KeyUp += new KeyEventHandler(delegate(object s, KeyEventArgs e) { FixtureLogKey("keyup", e); });
        targetForm.HandleCreated += new EventHandler(delegate(object s, EventArgs e) { ownedHwndReady = targetForm.Handle; });

        distractorForm = new Form();
        distractorForm.Text = distractorTitle;
        distractorForm.FormBorderStyle = FormBorderStyle.None;
        distractorForm.StartPosition = FormStartPosition.Manual;
        distractorForm.AutoScaleMode = AutoScaleMode.None;
        distractorForm.ClientSize = new Size(220, 90);
        distractorForm.Location = new Point(work.Right - 260, work.Bottom - 140);
        distractorCenterX = distractorForm.Location.X + distractorForm.ClientSize.Width / 2;
        distractorCenterY = distractorForm.Location.Y + distractorForm.ClientSize.Height / 2;
        distractorForm.BackColor = Color.FromArgb(140, 40, 60);
        distractorForm.ShowInTaskbar = false;
        // Create the hidden distractor handle on the UI thread now so the
        // monitor thread can post Show/Activate through BeginInvoke later.
        try { IntPtr warmDistractor = distractorForm.Handle; } catch { }

        targetForm.Shown += new EventHandler(delegate(object s, EventArgs e) {
          try { targetForm.Activate(); targetForm.Focus(); } catch { }
          ForceForeground(targetForm.Handle);
          uiReady.Set();
        });
        Application.Run(targetForm);
      } catch (Exception ex) {
        uiError = ex.ToString();
        try { uiReady.Set(); } catch { }
      }
    });
    uiThread.IsBackground = true;
    uiThread.Start();
    if (!uiReady.WaitOne(12000)) throw new Exception("owned fixture window did not appear");
    if (uiError != null) throw new Exception("owned fixture window failed: " + uiError);
    targetHwnd = ownedHwndReady;
    if (targetHwnd == IntPtr.Zero) throw new Exception("owned fixture window has no handle");
  }

  static void CheckFixtureTrigger() {
    if (!ownedMode || fixtureTriggerPath == null || distractorForm == null) return;
    bool exists = false;
    try { exists = File.Exists(fixtureTriggerPath); } catch { return; }
    if (!exists) { triggerArmed = true; return; }
    string content = "";
    try { content = File.ReadAllText(fixtureTriggerPath).Trim(); } catch { return; }
    if (content == "blur" && triggerArmed) {
      triggerArmed = false;
      Form form = distractorForm;
      bool posted = false;
      try {
        form.BeginInvoke(new Action(delegate() {
          try {
            if (!form.Visible) form.Show();
            distractorVisible = true;
            form.Activate();
            ForceForeground(form.Handle);
            LogEvent("{\"kind\":\"distractor\",\"t\":" + clock.ElapsedMilliseconds.ToString(CultureInfo.InvariantCulture)
              + ",\"foreground\":" + B(GetForegroundWindow() == form.Handle) + "}");
          } catch (Exception ex) {
            LogEvent("{\"kind\":\"distractor-error\",\"message\":\"" + JsonEscape(ex.Message) + "\"}");
          }
        }));
        posted = true;
      } catch { }
      if (!posted) triggerArmed = true;
    }
    if (content == "park" && triggerArmed) {
      triggerArmed = false;
      try {
        if (!distractorVisible) {
          LogEvent("{\"kind\":\"park-error\",\"message\":\"the helper distractor window is not visible\"}");
        } else {
          SetCursorPos(distractorCenterX, distractorCenterY);
          POINT parkCursor;
          GetCursorPos(out parkCursor);
          LogEvent("{\"kind\":\"park\",\"t\":" + clock.ElapsedMilliseconds.ToString(CultureInfo.InvariantCulture)
            + ",\"requested\":{\"x\":" + distractorCenterX.ToString(CultureInfo.InvariantCulture) + ",\"y\":" + distractorCenterY.ToString(CultureInfo.InvariantCulture) + "}"
            + ",\"cursor\":{\"x\":" + parkCursor.X.ToString(CultureInfo.InvariantCulture) + ",\"y\":" + parkCursor.Y.ToString(CultureInfo.InvariantCulture) + "}"
            + ",\"distractorVisible\":" + B(distractorVisible) + "}");
        }
      } catch (Exception ex) {
        LogEvent("{\"kind\":\"park-error\",\"message\":\"" + JsonEscape(ex.Message) + "\"}");
      }
    }
  }

  static void CloseOwnedForms() {
    if (!ownedMode || targetForm == null) return;
    try {
      Form target = targetForm;
      Form distractor = distractorForm;
      target.BeginInvoke(new Action(delegate() {
        try { if (distractor != null) distractor.Close(); } catch { }
        try { target.Close(); } catch { }
      }));
    } catch { }
    try { if (uiThread != null) uiThread.Join(2000); } catch { }
  }

  // ------------------------------------------------------------ target lookup
  static IntPtr ResolveByTitle(string wanted) {
    List<IntPtr> matches = new List<IntPtr>();
    EnumWindows(new EnumWindowsProc(delegate(IntPtr hwnd, IntPtr lParam) {
      if (!IsWindowVisible(hwnd)) return true;
      if (GetWindowTextLength(hwnd) <= 0) return true;
      if (WindowTitle(hwnd) == wanted) matches.Add(hwnd);
      return true;
    }), IntPtr.Zero);
    if (matches.Count != 1) throw new Exception("expected exactly one visible top-level window with the configured title, found " + matches.Count);
    return matches[0];
  }

  static IntPtr ResolveByProcess(string wanted) {
    string name = wanted;
    if (name.EndsWith(".exe", StringComparison.OrdinalIgnoreCase)) name = name.Substring(0, name.Length - 4);
    List<IntPtr> matches = new List<IntPtr>();
    EnumWindows(new EnumWindowsProc(delegate(IntPtr hwnd, IntPtr lParam) {
      if (!IsWindowVisible(hwnd)) return true;
      uint pid;
      GetWindowThreadProcessId(hwnd, out pid);
      if (pid == 0) return true;
      try {
        Process process = Process.GetProcessById((int)pid);
        if (string.Equals(process.ProcessName, name, StringComparison.OrdinalIgnoreCase)) matches.Add(hwnd);
      } catch { }
      return true;
    }), IntPtr.Zero);
    if (matches.Count != 1) throw new Exception("expected exactly one visible top-level window of the configured process, found " + matches.Count);
    return matches[0];
  }

  // -------------------------------------------------------------- capture
  static bool NonUniform(Bitmap bitmap) {
    Color first = bitmap.GetPixel(0, 0);
    for (int gy = 0; gy < 8; gy++) {
      for (int gx = 0; gx < 8; gx++) {
        int x = Math.Min(bitmap.Width - 1, (bitmap.Width - 1) * gx / 7);
        int y = Math.Min(bitmap.Height - 1, (bitmap.Height - 1) * gy / 7);
        Color c = bitmap.GetPixel(x, y);
        if (c.ToArgb() != first.ToArgb()) return true;
      }
    }
    return false;
  }

  static byte[] EncodeBitmap(Bitmap bitmap, string format, int quality) {
    using (MemoryStream stream = new MemoryStream()) {
      if (format == "png") {
        bitmap.Save(stream, ImageFormat.Png);
      } else {
        ImageCodecInfo codec = null;
        foreach (ImageCodecInfo candidate in ImageCodecInfo.GetImageEncoders()) {
          if (candidate.MimeType == "image/jpeg") { codec = candidate; break; }
        }
        if (codec == null) throw new Exception("no JPEG encoder available");
        EncoderParameters parameters = new EncoderParameters(1);
        parameters.Param[0] = new EncoderParameter(System.Drawing.Imaging.Encoder.Quality, (long)quality);
        bitmap.Save(stream, codec, parameters);
      }
      return stream.ToArray();
    }
  }

  // ------------------------------------------------------------- handlers
  static string HandleSample(int seq) {
    lock (inputLock) {
      ObserveLocked();
      POINT cursor;
      GetCursorPos(out cursor);
      string fields = "\"generation\":" + generation.ToString(CultureInfo.InvariantCulture)
        + ",\"state\":" + StateJson(lastState)
        + ",\"held\":" + HeldJsonLocked()
        + ",\"cursor\":{\"x\":" + cursor.X.ToString(CultureInfo.InvariantCulture) + ",\"y\":" + cursor.Y.ToString(CultureInfo.InvariantCulture) + "}";
      return ReplyOk(seq, fields);
    }
  }

  static string HandleMove(int seq, int epoch, int x, int y) {
    lock (inputLock) {
      string gate = GateLocked(epoch);
      if (gate != null) return ReplyErrHeld(seq, gate, gate);
      if (x < lastState.originX || y < lastState.originY || x >= lastState.originX + lastState.width || y >= lastState.originY + lastState.height) {
        return ReplyErrHeld(seq, "out_of_viewport", "the requested point is not inside the configured target");
      }
      int err;
      bool ok = SendMouseMoveAbs(x, y, out err);
      if (!ok) return ReplyErrHeld(seq, "sendinput_failed", "SendInput mouse move failed: " + err.ToString(CultureInfo.InvariantCulture));
      POINT cursor;
      GetCursorPos(out cursor);
      LogEvent("{\"kind\":\"input\",\"action\":\"move\",\"t\":" + clock.ElapsedMilliseconds.ToString(CultureInfo.InvariantCulture)
        + ",\"requested\":{\"x\":" + x.ToString(CultureInfo.InvariantCulture) + ",\"y\":" + y.ToString(CultureInfo.InvariantCulture) + "}"
        + ",\"cursor\":{\"x\":" + cursor.X.ToString(CultureInfo.InvariantCulture) + ",\"y\":" + cursor.Y.ToString(CultureInfo.InvariantCulture) + "}"
        + ",\"epoch\":" + epoch.ToString(CultureInfo.InvariantCulture) + "}");
      string fields = "\"generation\":" + generation.ToString(CultureInfo.InvariantCulture)
        + ",\"cursor\":{\"x\":" + cursor.X.ToString(CultureInfo.InvariantCulture) + ",\"y\":" + cursor.Y.ToString(CultureInfo.InvariantCulture) + "}"
        + ",\"held\":" + HeldJsonLocked();
      return ReplyOk(seq, fields);
    }
  }

  // Explicit restore channel: ONLY the adapter's move-restore branch sends
  // `input restore`. The previous cursor may legitimately be outside the
  // configured target; foreground/existence/visibility/epoch/estop are still
  // enforced by GateLocked, and no ordinary move can reach this path.
  static string HandleRestoreMove(int seq, int epoch, int x, int y) {
    lock (inputLock) {
      string gate = GateLocked(epoch);
      if (gate != null) return ReplyErrHeld(seq, gate, gate);
      int err;
      bool ok = SendMouseMoveAbs(x, y, out err);
      if (!ok) return ReplyErrHeld(seq, "sendinput_failed", "SendInput restore mouse move failed: " + err.ToString(CultureInfo.InvariantCulture));
      POINT cursor;
      GetCursorPos(out cursor);
      LogEvent("{\"kind\":\"input\",\"action\":\"move\",\"restore\":true,\"t\":" + clock.ElapsedMilliseconds.ToString(CultureInfo.InvariantCulture)
        + ",\"requested\":{\"x\":" + x.ToString(CultureInfo.InvariantCulture) + ",\"y\":" + y.ToString(CultureInfo.InvariantCulture) + "}"
        + ",\"cursor\":{\"x\":" + cursor.X.ToString(CultureInfo.InvariantCulture) + ",\"y\":" + cursor.Y.ToString(CultureInfo.InvariantCulture) + "}"
        + ",\"epoch\":" + epoch.ToString(CultureInfo.InvariantCulture) + "}");
      string fields = "\"generation\":" + generation.ToString(CultureInfo.InvariantCulture)
        + ",\"cursor\":{\"x\":" + cursor.X.ToString(CultureInfo.InvariantCulture) + ",\"y\":" + cursor.Y.ToString(CultureInfo.InvariantCulture) + "}"
        + ",\"held\":" + HeldJsonLocked();
      return ReplyOk(seq, fields);
    }
  }

  static bool SendMouseMoveAndDown(int x, int y, string button, out int inserted, out int error) {
    inserted = 0; error = 0;
    int vx = GetSystemMetrics(76), vy = GetSystemMetrics(77);
    int vw = GetSystemMetrics(78), vh = GetSystemMetrics(79);
    if (vw <= 1 || vh <= 1) return false;
    int nx = (int)Math.Round((double)(x - vx) * 65535.0 / (double)(vw - 1));
    int ny = (int)Math.Round((double)(y - vy) * 65535.0 / (double)(vh - 1));
    if (nx < 0) nx = 0; if (nx > 65535) nx = 65535;
    if (ny < 0) ny = 0; if (ny > 65535) ny = 65535;
    uint downFlags;
    if (!ButtonFlags(button, true, out downFlags)) return false;
    MOUSEINPUT moveMi = new MOUSEINPUT();
    moveMi.dx = nx; moveMi.dy = ny; moveMi.dwFlags = 0x0001u | 0x8000u | 0x4000u;
    MOUSEINPUT downMi = new MOUSEINPUT();
    downMi.dwFlags = downFlags;
    INPUT[] inputs = new INPUT[2];
    inputs[0].type = 0; inputs[0].u.mi = moveMi;
    inputs[1].type = 0; inputs[1].u.mi = downMi;
    uint sent = SendInput(2, inputs, Marshal.SizeOf(typeof(INPUT)));
    error = Marshal.GetLastWin32Error();
    inserted = (int)sent;
    return sent == 2;
  }

  // Atomically move the pointer onto the target point and press the button in
  // one SendInput call. Used by click and the start of a drag so another
  // window activity (or the user moving the mouse) cannot separate the
  // planned coordinate from the press.
  static string HandleMoveDown(int seq, int epoch, int x, int y, string button) {
    lock (inputLock) {
      if (!(button == "left" || button == "right" || button == "middle")) return ReplyErrHeld(seq, "invalid_request", "unknown button");
      string gate = GateLocked(epoch);
      if (gate != null) return ReplyErrHeld(seq, gate, gate);
      if (heldButtons.Contains(button)) return ReplyErrHeld(seq, "already_pressed", "button already held");
      if (x < lastState.originX || y < lastState.originY || x >= lastState.originX + lastState.width || y >= lastState.originY + lastState.height) {
        return ReplyErrHeld(seq, "out_of_viewport", "the requested point is not inside the configured target");
      }
      int inserted, err;
      bool ok = SendMouseMoveAndDown(x, y, button, out inserted, out err);
      POINT cursor; GetCursorPos(out cursor);
      if (!ok) {
        LogEvent("{\"kind\":\"input\",\"action\":\"move_down_failed\",\"t\":" + clock.ElapsedMilliseconds.ToString(CultureInfo.InvariantCulture)
          + ",\"requested\":{\"x\":" + x.ToString(CultureInfo.InvariantCulture) + ",\"y\":" + y.ToString(CultureInfo.InvariantCulture) + "}"
          + ",\"inserted\":" + inserted.ToString(CultureInfo.InvariantCulture) + ",\"error\":" + err.ToString(CultureInfo.InvariantCulture) + "}");
        return ReplyErrHeld(seq, "sendinput_failed", "SendInput move+button down inserted " + inserted.ToString(CultureInfo.InvariantCulture) + " of 2 events: " + err.ToString(CultureInfo.InvariantCulture));
      }
      heldButtons.Add(button);
      LogEvent("{\"kind\":\"input\",\"action\":\"move_down\",\"t\":" + clock.ElapsedMilliseconds.ToString(CultureInfo.InvariantCulture)
        + ",\"requested\":{\"x\":" + x.ToString(CultureInfo.InvariantCulture) + ",\"y\":" + y.ToString(CultureInfo.InvariantCulture) + "}"
        + ",\"cursor\":{\"x\":" + cursor.X.ToString(CultureInfo.InvariantCulture) + ",\"y\":" + cursor.Y.ToString(CultureInfo.InvariantCulture) + "}"
        + ",\"button\":\"" + button + "\",\"epoch\":" + epoch.ToString(CultureInfo.InvariantCulture) + "}");
      string fields = "\"generation\":" + generation.ToString(CultureInfo.InvariantCulture)
        + ",\"cursor\":{\"x\":" + cursor.X.ToString(CultureInfo.InvariantCulture) + ",\"y\":" + cursor.Y.ToString(CultureInfo.InvariantCulture) + "}"
        + ",\"held\":" + HeldJsonLocked();
      return ReplyOk(seq, fields);
    }
  }

  static string HandleButton(int seq, int epoch, string button, bool down) {
    lock (inputLock) {
      if (!(button == "left" || button == "right" || button == "middle")) return ReplyErrHeld(seq, "invalid_request", "unknown button");
      if (down) {
        string gate = GateLocked(epoch);
        if (gate != null) return ReplyErrHeld(seq, gate, gate);
        if (heldButtons.Contains(button)) return ReplyErrHeld(seq, "already_pressed", "button already held");
        POINT pointerNow;
        GetCursorPos(out pointerNow);
        if (pointerNow.X < lastState.originX || pointerNow.Y < lastState.originY
            || pointerNow.X >= lastState.originX + lastState.width || pointerNow.Y >= lastState.originY + lastState.height) {
          return ReplyErrHeld(seq, "out_of_viewport", "the pointer is not over the configured target");
        }
        int err;
        if (!SendButtonEvent(button, true, out err)) return ReplyErrHeld(seq, "sendinput_failed", "SendInput button down failed: " + err.ToString(CultureInfo.InvariantCulture));
        heldButtons.Add(button);
        LogEvent("{\"kind\":\"input\",\"action\":\"button_down\",\"t\":" + clock.ElapsedMilliseconds.ToString(CultureInfo.InvariantCulture) + ",\"button\":\"" + button + "\",\"epoch\":" + epoch.ToString(CultureInfo.InvariantCulture) + "}");
        return ReplyOk(seq, "\"generation\":" + generation.ToString(CultureInfo.InvariantCulture) + ",\"held\":" + HeldJsonLocked());
      } else {
        if (!heldButtons.Contains(button)) return ReplyErrHeld(seq, "not_pressed", "button is not held");
        int err;
        if (!SendButtonEvent(button, false, out err)) return ReplyErrHeld(seq, "sendinput_failed", "SendInput button up failed: " + err.ToString(CultureInfo.InvariantCulture));
        heldButtons.Remove(button);
        LogEvent("{\"kind\":\"input\",\"action\":\"button_up\",\"t\":" + clock.ElapsedMilliseconds.ToString(CultureInfo.InvariantCulture) + ",\"button\":\"" + button + "\"}");
        return ReplyOk(seq, "\"generation\":" + generation.ToString(CultureInfo.InvariantCulture) + ",\"held\":" + HeldJsonLocked());
      }
    }
  }

  static string HandleKey(int seq, int epoch, string key, bool down) {
    lock (inputLock) {
      if (!ValidKeyName(key)) return ReplyErrHeld(seq, "invalid_request", "unknown key name");
      ushort vk = VkFor(key);
      if (down) {
        string gate = GateLocked(epoch);
        if (gate != null) return ReplyErrHeld(seq, gate, gate);
        if (heldKeys.Contains(key)) return ReplyErrHeld(seq, "already_pressed", "key already held");
        int err;
        if (!SendKeyEvent(vk, false, out err)) return ReplyErrHeld(seq, "sendinput_failed", "SendInput key down failed: " + err.ToString(CultureInfo.InvariantCulture));
        heldKeys.Add(key);
        LogEvent("{\"kind\":\"input\",\"action\":\"key_down\",\"t\":" + clock.ElapsedMilliseconds.ToString(CultureInfo.InvariantCulture) + ",\"key\":\"" + key + "\",\"epoch\":" + epoch.ToString(CultureInfo.InvariantCulture) + "}");
        return ReplyOk(seq, "\"generation\":" + generation.ToString(CultureInfo.InvariantCulture) + ",\"held\":" + HeldJsonLocked());
      } else {
        if (!heldKeys.Contains(key)) return ReplyErrHeld(seq, "not_pressed", "key is not held");
        int err;
        if (!SendKeyEvent(vk, true, out err)) return ReplyErrHeld(seq, "sendinput_failed", "SendInput key up failed: " + err.ToString(CultureInfo.InvariantCulture));
        heldKeys.Remove(key);
        LogEvent("{\"kind\":\"input\",\"action\":\"key_up\",\"t\":" + clock.ElapsedMilliseconds.ToString(CultureInfo.InvariantCulture) + ",\"key\":\"" + key + "\"}");
        return ReplyOk(seq, "\"generation\":" + generation.ToString(CultureInfo.InvariantCulture) + ",\"held\":" + HeldJsonLocked());
      }
    }
  }

  static int WheelNotches(double pixels) {
    if (pixels == 0.0) return 0;
    int count = (int)Math.Round(Math.Abs(pixels) / 40.0);
    if (count < 1) count = 1;
    if (count > 50) count = 50;
    return pixels > 0 ? count : -count;
  }

  static string HandleWheel(int seq, int epoch, double dx, double dy) {
    lock (inputLock) {
      string gate = GateLocked(epoch);
      if (gate != null) return ReplyErrHeld(seq, gate, gate);
      POINT pointerNow;
      GetCursorPos(out pointerNow);
      if (pointerNow.X < lastState.originX || pointerNow.Y < lastState.originY
          || pointerNow.X >= lastState.originX + lastState.width || pointerNow.Y >= lastState.originY + lastState.height) {
        return ReplyErrHeld(seq, "out_of_viewport", "the pointer is not over the configured target");
      }
      int nx = WheelNotches(dx);
      int ny = WheelNotches(dy);
      int insertedX = 0, insertedY = 0;
      int lastErr = 0;
      for (int i = 0; i < Math.Abs(ny); i++) {
        int err;
        if (!SendWheelEvent(false, ny < 0 ? -120 : 120, out err)) { lastErr = err; break; }
        insertedY++;
      }
      for (int i = 0; i < Math.Abs(nx); i++) {
        int err;
        if (!SendWheelEvent(true, nx < 0 ? -120 : 120, out err)) { lastErr = err; break; }
        insertedX++;
      }
      LogEvent("{\"kind\":\"input\",\"action\":\"wheel\",\"t\":" + clock.ElapsedMilliseconds.ToString(CultureInfo.InvariantCulture)
        + ",\"dxPixels\":" + dx.ToString("R", CultureInfo.InvariantCulture) + ",\"dyPixels\":" + dy.ToString("R", CultureInfo.InvariantCulture)
        + ",\"notchesX\":" + nx.ToString(CultureInfo.InvariantCulture) + ",\"notchesY\":" + ny.ToString(CultureInfo.InvariantCulture)
        + ",\"insertedX\":" + insertedX.ToString(CultureInfo.InvariantCulture) + ",\"insertedY\":" + insertedY.ToString(CultureInfo.InvariantCulture) + "}");
      if (Math.Abs(ny) > 0 && insertedY < Math.Abs(ny)) {
        return ReplyErrHeld(seq, "sendinput_failed", "SendInput wheel failed after " + insertedY.ToString(CultureInfo.InvariantCulture) + " vertical steps: " + lastErr.ToString(CultureInfo.InvariantCulture));
      }
      if (Math.Abs(nx) > 0 && insertedX < Math.Abs(nx)) {
        return ReplyErrHeld(seq, "sendinput_failed", "SendInput horizontal wheel failed after " + insertedX.ToString(CultureInfo.InvariantCulture) + " steps: " + lastErr.ToString(CultureInfo.InvariantCulture));
      }
      string fields = "\"generation\":" + generation.ToString(CultureInfo.InvariantCulture)
        + ",\"notchesX\":" + nx.ToString(CultureInfo.InvariantCulture)
        + ",\"notchesY\":" + ny.ToString(CultureInfo.InvariantCulture)
        + ",\"held\":" + HeldJsonLocked();
      return ReplyOk(seq, fields);
    }
  }

  static List<string> ParseSpec(string spec, List<string> held, bool allWhenStar) {
    List<string> selected = new List<string>();
    if (spec == "-") return selected;
    if (spec == "*") { if (allWhenStar) selected.AddRange(held); return selected; }
    foreach (string part in spec.Split(new char[] { ',' }, StringSplitOptions.RemoveEmptyEntries)) {
      selected.Add(part);
    }
    return selected;
  }

  static string HandleRelease(int seq, string keysSpec, string buttonsSpec) {
    lock (inputLock) {
      List<string> keys = ParseSpec(keysSpec, SortedKeys(), true);
      List<string> buttons = ParseSpec(buttonsSpec, SortedButtons(), true);
      ReleaseResult result = ReleaseSelectedLocked(keys, buttons);
      LogEvent("{\"kind\":\"release\",\"t\":" + clock.ElapsedMilliseconds.ToString(CultureInfo.InvariantCulture)
        + ",\"released\":" + Arr(result.released) + ",\"failures\":" + result.failures.ToString(CultureInfo.InvariantCulture)
        + ",\"held\":" + HeldJsonLocked() + "}");
      string fields = "\"released\":" + Arr(result.released) + ",\"failures\":" + result.failures.ToString(CultureInfo.InvariantCulture)
        + ",\"held\":" + HeldJsonLocked();
      if (result.failures > 0) {
        return "{\"type\":\"reply\",\"seq\":" + seq.ToString(CultureInfo.InvariantCulture) + ",\"ok\":false,\"code\":\"release_failed\",\"message\":\"SendInput could not lift every selected input\",\"released\":" + Arr(result.released) + ",\"held\":" + HeldJsonLocked() + "}";
      }
      return ReplyOk(seq, fields);
    }
  }

  static string HandleStop(int seq) {
    lock (inputLock) {
      helperStopped = true;
      ReleaseResult result = ReleaseAllLocked();
      LogEvent("{\"kind\":\"stop\",\"t\":" + clock.ElapsedMilliseconds.ToString(CultureInfo.InvariantCulture)
        + ",\"released\":" + Arr(result.released) + ",\"failures\":" + result.failures.ToString(CultureInfo.InvariantCulture) + "}");
      string fields = "\"generation\":" + generation.ToString(CultureInfo.InvariantCulture)
        + ",\"released\":" + Arr(result.released) + ",\"failures\":" + result.failures.ToString(CultureInfo.InvariantCulture)
        + ",\"held\":" + HeldJsonLocked();
      return ReplyOk(seq, fields);
    }
  }

  static string HandleFocus(int seq, int epoch, int restore) {
    lock (inputLock) {
      ObserveLocked();
      if (helperStopped) return ReplyErr(seq, "estop", "device stopped");
      if (!lastState.exists) return ReplyErr(seq, "target_detached", "target is gone");
      if (!lastState.visible) return ReplyErr(seq, "target_hidden", "target is not visible");
      if (epoch != generation) return ReplyErr(seq, "epoch_mismatch", "scene epoch is " + generation.ToString(CultureInfo.InvariantCulture));
      IntPtr previous = GetForegroundWindow();
      bool targetAlready = previous == targetHwnd;
      if (!targetAlready) {
        if (ownedMode && targetForm != null) {
          try {
            targetForm.Invoke(new Action(delegate() {
              try { targetForm.Activate(); targetForm.Focus(); } catch { }
            }));
          } catch { }
        }
        ForceForeground(targetHwnd);
      }
      bool focused = GetForegroundWindow() == targetHwnd;
      if (!focused) {
        LogEvent("{\"kind\":\"focus\",\"t\":" + clock.ElapsedMilliseconds.ToString(CultureInfo.InvariantCulture) + ",\"ok\":false}");
        return ReplyErr(seq, "not_foreground", "could not bring target to the foreground");
      }
      bool restored = false;
      string note = "focus foreground";
      if (restore != 0) {
        if (previous != IntPtr.Zero && previous != targetHwnd && IsWindow(previous) && IsWindowVisible(previous)) {
          SetForegroundWindow(previous);
          for (int i = 0; i < 10 && GetForegroundWindow() != previous; i++) { Thread.Sleep(20); SetForegroundWindow(previous); }
          restored = GetForegroundWindow() == previous;
          note = restored ? "focus restored to previous window" : "focus restore failed";
        } else {
          note = "restore: no previous window";
        }
      }
      LogEvent("{\"kind\":\"focus\",\"t\":" + clock.ElapsedMilliseconds.ToString(CultureInfo.InvariantCulture)
        + ",\"ok\":true,\"restored\":" + B(restored) + ",\"hadTarget\":" + B(targetAlready) + "}");
      string fields = "\"foreground\":" + B(focused) + ",\"restored\":" + B(restored)
        + ",\"generation\":" + generation.ToString(CultureInfo.InvariantCulture)
        + ",\"detail\":\"" + JsonEscape(note) + "\"";
      return ReplyOk(seq, fields);
    }
  }

  static string HandleCapture(int seq, int epoch, string format, int quality, string scale, int roiX, int roiY, int roiW, int roiH) {
    TargetState snapshot;
    lock (inputLock) {
      ObserveLocked();
      if (!lastState.exists) return ReplyErr(seq, "target_detached", "target is gone");
      if (!lastState.visible) return ReplyErr(seq, "target_hidden", "target is not visible");
      if (!lastState.foreground) return ReplyErr(seq, "not_foreground", "target is not in the foreground");
      if (epoch != generation) return ReplyErr(seq, "epoch_mismatch", "scene epoch is " + generation.ToString(CultureInfo.InvariantCulture) + ", request expected " + epoch.ToString(CultureInfo.InvariantCulture));
      if (!(format == "png" || format == "jpeg")) return ReplyErr(seq, "unsupported_format", "only png and jpeg are supported");
      if (!(scale == "css" || scale == "device")) return ReplyErr(seq, "unsupported_scale", "only css and device scales are supported");
      if (roiX < 0 || roiY < 0 || roiW <= 0 || roiH <= 0) return ReplyErr(seq, "roi_outside_viewport", "ROI is empty or negative");
      snapshot = CloneState(lastState);
    }
    try {
      double dpr = snapshot.dpi / 96.0;
      if (dpr <= 0.0) return ReplyErr(seq, "capture_failed", "invalid DPI");
      int clientW = snapshot.width, clientH = snapshot.height;
      int devX, devY, devW, devH;
      if (scale == "device") {
        devX = (int)Math.Round(roiX * dpr);
        devY = (int)Math.Round(roiY * dpr);
        if (devX >= clientW) devX = clientW - 1;
        if (devY >= clientH) devY = clientH - 1;
        int devX2 = (int)Math.Round((roiX + roiW) * dpr);
        int devY2 = (int)Math.Round((roiY + roiH) * dpr);
        if (devX2 <= devX) devX2 = devX + 1;
        if (devY2 <= devY) devY2 = devY + 1;
        if (devX2 > clientW) devX2 = clientW;
        if (devY2 > clientH) devY2 = clientH;
        devW = devX2 - devX; devH = devY2 - devY;
      } else {
        devX = (int)Math.Floor(roiX * dpr);
        devY = (int)Math.Floor(roiY * dpr);
        if (devX >= clientW) devX = clientW - 1;
        if (devY >= clientH) devY = clientH - 1;
        int devX2 = (int)Math.Ceiling((roiX + roiW) * dpr);
        int devY2 = (int)Math.Ceiling((roiY + roiH) * dpr);
        if (devX2 <= devX) devX2 = devX + 1;
        if (devY2 <= devY) devY2 = devY + 1;
        if (devX2 > clientW) devX2 = clientW;
        if (devY2 > clientH) devY2 = clientH;
        devW = devX2 - devX; devH = devY2 - devY;
      }
      if (devW <= 0 || devH <= 0) return ReplyErr(seq, "capture_failed", "empty device region");
      byte[] bytes;
      int outW, outH, outOriginX, outOriginY;
      bool nonUniform;
      using (Bitmap source = new Bitmap(devW, devH, PixelFormat.Format24bppRgb)) {
        using (Graphics graphics = Graphics.FromImage(source)) {
          graphics.CopyFromScreen(snapshot.originX + devX, snapshot.originY + devY, 0, 0, new Size(devW, devH), CopyPixelOperation.SourceCopy);
        }
        nonUniform = NonUniform(source);
        if (scale == "css") {
          using (Bitmap resized = new Bitmap(roiW, roiH, PixelFormat.Format24bppRgb)) {
            using (Graphics graphics = Graphics.FromImage(resized)) {
              graphics.InterpolationMode = InterpolationMode.HighQualityBicubic;
              graphics.PixelOffsetMode = PixelOffsetMode.HighQuality;
              graphics.DrawImage(source, new Rectangle(0, 0, roiW, roiH), 0, 0, devW, devH, GraphicsUnit.Pixel);
            }
            bytes = EncodeBitmap(resized, format, quality);
          }
          outW = roiW; outH = roiH; outOriginX = roiX; outOriginY = roiY;
        } else {
          bytes = EncodeBitmap(source, format, quality);
          outW = devW; outH = devH; outOriginX = devX; outOriginY = devY;
        }
      }
      LogEvent("{\"kind\":\"capture\",\"t\":" + clock.ElapsedMilliseconds.ToString(CultureInfo.InvariantCulture)
        + ",\"format\":\"" + format + "\",\"scale\":\"" + scale + "\",\"width\":" + outW.ToString(CultureInfo.InvariantCulture)
        + ",\"height\":" + outH.ToString(CultureInfo.InvariantCulture) + ",\"originDevX\":" + outOriginX.ToString(CultureInfo.InvariantCulture)
        + ",\"originDevY\":" + outOriginY.ToString(CultureInfo.InvariantCulture) + ",\"bytes\":" + bytes.Length.ToString(CultureInfo.InvariantCulture)
        + ",\"nonUniform\":" + B(nonUniform) + ",\"clientWidth\":" + clientW.ToString(CultureInfo.InvariantCulture)
        + ",\"clientHeight\":" + clientH.ToString(CultureInfo.InvariantCulture) + "}");
      string fields = "\"width\":" + outW.ToString(CultureInfo.InvariantCulture)
        + ",\"height\":" + outH.ToString(CultureInfo.InvariantCulture)
        + ",\"originDevX\":" + outOriginX.ToString(CultureInfo.InvariantCulture)
        + ",\"originDevY\":" + outOriginY.ToString(CultureInfo.InvariantCulture)
        + ",\"scale\":\"" + scale + "\",\"dpr\":" + dpr.ToString("R", CultureInfo.InvariantCulture)
        + ",\"bytesB64\":\"" + Convert.ToBase64String(bytes) + "\"";
      return ReplyOk(seq, fields);
    } catch (Exception ex) {
      LogEvent("{\"kind\":\"capture-error\",\"message\":\"" + JsonEscape(ex.Message) + "\"}");
      return ReplyErr(seq, "capture_failed", ex.Message);
    }
  }

  static void CleanupCore(out List<string> released, out int failures, out bool cursorRestored, out bool foregroundRestored) {
    ReleaseResult result;
    lock (inputLock) {
      shuttingDown = true;
      result = ReleaseAllLocked();
    }
    released = result.released;
    failures = result.failures;
    CloseOwnedForms();
    POINT cursor;
    GetCursorPos(out cursor);
    cursorRestored = (cursor.X == initialCursorX && cursor.Y == initialCursorY);
    for (int attempt = 0; attempt < 4 && !cursorRestored; attempt++) {
      try { SetCursorPos(initialCursorX, initialCursorY); } catch { }
      GetCursorPos(out cursor);
      cursorRestored = (cursor.X == initialCursorX && cursor.Y == initialCursorY);
      if (!cursorRestored) Thread.Sleep(20);
    }
    foregroundRestored = false;
    bool foregroundRestoreApplicable = ownedMode && initialForeground != IntPtr.Zero && initialForeground != targetHwnd && IsWindow(initialForeground) && IsWindowVisible(initialForeground);
    if (foregroundRestoreApplicable) {
      foregroundRestored = RestoreForegroundBestEffort(initialForeground);
    }
    try {
      LogEvent("{\"kind\":\"exit\",\"t\":" + clock.ElapsedMilliseconds.ToString(CultureInfo.InvariantCulture)
        + ",\"pid\":" + Process.GetCurrentProcess().Id.ToString(CultureInfo.InvariantCulture)
        + ",\"released\":" + Arr(released) + ",\"failures\":" + failures.ToString(CultureInfo.InvariantCulture)
        + ",\"cursorBefore\":{\"x\":" + initialCursorX.ToString(CultureInfo.InvariantCulture) + ",\"y\":" + initialCursorY.ToString(CultureInfo.InvariantCulture) + "}"
        + ",\"cursorAfter\":{\"x\":" + cursor.X.ToString(CultureInfo.InvariantCulture) + ",\"y\":" + cursor.Y.ToString(CultureInfo.InvariantCulture) + "}"
        + ",\"cursorRestored\":" + B(cursorRestored)
        + ",\"foregroundRestored\":" + B(foregroundRestored)
        + ",\"foregroundRestoreApplicable\":" + B(foregroundRestoreApplicable) + "}");
    } catch { }
    lock (logLock) {
      if (fixtureLog != null) {
        try { fixtureLog.Flush(); fixtureLog.Dispose(); } catch { }
        fixtureLog = null;
      }
    }
  }

  static string HandleShutdown(int seq) {
    List<string> released;
    int failures;
    bool cursorRestored, foregroundRestored;
    CleanupCore(out released, out failures, out cursorRestored, out foregroundRestored);
    string fields = "\"released\":" + Arr(released) + ",\"failures\":" + failures.ToString(CultureInfo.InvariantCulture)
      + ",\"cursorRestored\":" + B(cursorRestored) + ",\"foregroundRestored\":" + B(foregroundRestored);
    return ReplyOk(seq, fields);
  }

  // ------------------------------------------------------------ monitor thread
  static void MonitorLoop() {
    try { SetThreadDpiAwarenessContext(new IntPtr(-4)); } catch { }
    while (!shuttingDown) {
      try {
        Thread.Sleep(20);
        if (shuttingDown) break;
        CheckFixtureTrigger();
        lock (inputLock) {
          if (shuttingDown) break;
          ObserveLocked();
        }
      } catch {
        try { Thread.Sleep(20); } catch { }
      }
    }
  }

  // -------------------------------------------------------------- main
  static int Run(string[] args) {
    try {
      try { Console.OutputEncoding = new UTF8Encoding(false); } catch { }
      SetProcessDpiAwarenessContext(new IntPtr(-4));
      SetThreadDpiAwarenessContext(new IntPtr(-4));

      string title = null, processName = null;
      for (int i = 0; i < args.Length; i++) {
        string arg = args[i];
        if (arg == "--owned-fixture") ownedMode = true;
        else if (arg == "--title") { if (i + 1 >= args.Length) throw new ArgumentException("--title needs a value"); title = args[++i]; }
        else if (arg == "--process") { if (i + 1 >= args.Length) throw new ArgumentException("--process needs a value"); processName = args[++i]; }
        else if (arg == "--fixture-log") { if (i + 1 >= args.Length) throw new ArgumentException("--fixture-log needs a value"); fixtureLogPath = args[++i]; }
        else if (arg == "--fixture-trigger") { if (i + 1 >= args.Length) throw new ArgumentException("--fixture-trigger needs a value"); fixtureTriggerPath = args[++i]; }
        else throw new ArgumentException("unknown helper argument: " + arg);
      }
      int modes = (ownedMode ? 1 : 0) + (title != null ? 1 : 0) + (processName != null ? 1 : 0);
      if (modes != 1) throw new ArgumentException("exactly one of --owned-fixture, --title or --process is required");
      if (title != null && title.Length == 0) throw new ArgumentException("--title must not be empty");
      if (processName != null && processName.Trim().Length == 0) throw new ArgumentException("--process must not be empty");
      if (!ownedMode && (fixtureLogPath != null || fixtureTriggerPath != null)) throw new ArgumentException("fixture options require --owned-fixture");

      if (fixtureLogPath != null) {
        fixtureLog = new StreamWriter(new FileStream(fixtureLogPath, FileMode.Create, FileAccess.Write, FileShare.ReadWrite), new UTF8Encoding(false));
        fixtureLog.AutoFlush = true;
      }

      POINT initialCursor;
      GetCursorPos(out initialCursor);
      initialCursorX = initialCursor.X; initialCursorY = initialCursor.Y;
      initialForeground = GetForegroundWindow();
      initialForegroundUsableAtStart = initialForeground != IntPtr.Zero && IsWindow(initialForeground) && IsWindowVisible(initialForeground);

      if (ownedMode) {
        ownedTitle = "HyperReact native fixture " + Guid.NewGuid().ToString("N");
        distractorTitle = "HyperReact distractor " + Guid.NewGuid().ToString("N");
        StartOwnedFixture();
        ForceForeground(targetHwnd);
      } else if (title != null) {
        targetHwnd = ResolveByTitle(title);
      } else {
        targetHwnd = ResolveByProcess(processName);
      }

      lastState = SampleTarget();
      generation = 1;

      LogEvent("{\"kind\":\"init\",\"t\":0,\"pid\":" + Process.GetCurrentProcess().Id.ToString(CultureInfo.InvariantCulture)
        + ",\"mode\":\"" + (ownedMode ? "owned-fixture" : (title != null ? "title" : "process")) + "\""
        + ",\"title\":\"" + JsonEscape(lastState.title) + "\""
        + ",\"state\":" + StateJson(lastState)
        + ",\"monitorCount\":" + GetSystemMetrics(80).ToString(CultureInfo.InvariantCulture)
        + ",\"systemDpi\":" + GetDpiForSystem().ToString(CultureInfo.InvariantCulture)
        + ",\"screenWidth\":" + GetSystemMetrics(0).ToString(CultureInfo.InvariantCulture)
        + ",\"screenHeight\":" + GetSystemMetrics(1).ToString(CultureInfo.InvariantCulture)
        + ",\"is64BitProcess\":" + B(Environment.Is64BitProcess)
        + ",\"osVersion\":\"" + JsonEscape(Environment.OSVersion.VersionString) + "\""
        + ",\"cursorBefore\":{\"x\":" + initialCursorX.ToString(CultureInfo.InvariantCulture) + ",\"y\":" + initialCursorY.ToString(CultureInfo.InvariantCulture) + "}"
        + ",\"foregroundIsTarget\":" + B(GetForegroundWindow() == targetHwnd)
        + ",\"foregroundBeforeUsable\":" + B(initialForegroundUsableAtStart) + "}");

      string ready = "{\"type\":\"ready\",\"ok\":true,\"generation\":1,\"state\":" + StateJson(lastState)
        + ",\"mode\":\"" + (ownedMode ? "owned-fixture" : (title != null ? "title" : "process")) + "\"}";
      WriteLine(ready);

      Thread monitor = new Thread(new ThreadStart(MonitorLoop));
      monitor.IsBackground = true;
      monitor.Start();

      while (true) {
        string line;
        try { line = Console.In.ReadLine(); } catch { line = null; }
        if (line == null) {
          List<string> released; int failures; bool cursorRestored, foregroundRestored;
          CleanupCore(out released, out failures, out cursorRestored, out foregroundRestored);
          return 0;
        }
        line = line.Trim();
        if (line.Length == 0) continue;
        string[] parts = line.Split(new char[] { ' ' }, StringSplitOptions.RemoveEmptyEntries);
        if (parts.Length < 2) { WriteLine(ReplyErr(0, "invalid_request", "malformed command")); continue; }
        string command = parts[0];
        int seq;
        if (!int.TryParse(parts[parts.Length - 1], NumberStyles.Integer, CultureInfo.InvariantCulture, out seq)) {
          WriteLine(ReplyErr(0, "invalid_request", "command has no sequence number"));
          continue;
        }
        string reply;
        try {
          if (command == "sample") {
            reply = HandleSample(seq);
          } else if (command == "stop") {
            reply = HandleStop(seq);
          } else if (command == "shutdown") {
            reply = HandleShutdown(seq);
            WriteLine(reply);
            return 0;
          } else if (command == "release") {
            if (parts.Length != 4) reply = ReplyErrHeld(seq, "invalid_request", "release keys buttons seq");
            else reply = HandleRelease(seq, parts[1], parts[2]);
          } else if (command == "focus") {
            if (parts.Length != 4) reply = ReplyErr(seq, "invalid_request", "focus epoch restore seq");
            else reply = HandleFocus(seq, int.Parse(parts[1], CultureInfo.InvariantCulture), int.Parse(parts[2], CultureInfo.InvariantCulture));
          } else if (command == "capture") {
            if (parts.Length != 10) reply = ReplyErr(seq, "invalid_request", "capture epoch format quality scale roiX roiY roiW roiH seq");
            else reply = HandleCapture(seq,
              int.Parse(parts[1], CultureInfo.InvariantCulture), parts[2],
              int.Parse(parts[3], CultureInfo.InvariantCulture), parts[4],
              int.Parse(parts[5], CultureInfo.InvariantCulture), int.Parse(parts[6], CultureInfo.InvariantCulture),
              int.Parse(parts[7], CultureInfo.InvariantCulture), int.Parse(parts[8], CultureInfo.InvariantCulture));
          } else if (command == "input") {
            if (parts.Length < 4) {
              reply = ReplyErrHeld(seq, "invalid_request", "malformed input command");
            } else {
              string action = parts[1];
              if (action == "move") {
                if (parts.Length != 6) reply = ReplyErrHeld(seq, "invalid_request", "input move epoch x y seq");
                else reply = HandleMove(seq, int.Parse(parts[2], CultureInfo.InvariantCulture), int.Parse(parts[3], CultureInfo.InvariantCulture), int.Parse(parts[4], CultureInfo.InvariantCulture));
              } else if (action == "restore") {
                if (parts.Length != 6) reply = ReplyErrHeld(seq, "invalid_request", "input restore epoch x y seq");
                else reply = HandleRestoreMove(seq, int.Parse(parts[2], CultureInfo.InvariantCulture), int.Parse(parts[3], CultureInfo.InvariantCulture), int.Parse(parts[4], CultureInfo.InvariantCulture));
              } else if (action == "movedown") {
                if (parts.Length != 7) reply = ReplyErrHeld(seq, "invalid_request", "input movedown epoch x y button seq");
                else reply = HandleMoveDown(seq, int.Parse(parts[2], CultureInfo.InvariantCulture), int.Parse(parts[3], CultureInfo.InvariantCulture), int.Parse(parts[4], CultureInfo.InvariantCulture), parts[5]);
              } else if (action == "down" || action == "up") {
                if (parts.Length != 5) reply = ReplyErrHeld(seq, "invalid_request", "input down|up epoch button seq");
                else reply = HandleButton(seq, int.Parse(parts[2], CultureInfo.InvariantCulture), parts[3], action == "down");
              } else if (action == "keydown" || action == "keyup") {
                if (parts.Length != 5) reply = ReplyErrHeld(seq, "invalid_request", "input keydown|keyup epoch key seq");
                else reply = HandleKey(seq, int.Parse(parts[2], CultureInfo.InvariantCulture), parts[3], action == "keydown");
              } else if (action == "wheel") {
                if (parts.Length != 6) reply = ReplyErrHeld(seq, "invalid_request", "input wheel epoch dx dy seq");
                else reply = HandleWheel(seq, int.Parse(parts[2], CultureInfo.InvariantCulture),
                  double.Parse(parts[3], NumberStyles.Float, CultureInfo.InvariantCulture),
                  double.Parse(parts[4], NumberStyles.Float, CultureInfo.InvariantCulture));
              } else {
                reply = ReplyErrHeld(seq, "invalid_request", "unknown input action");
              }
            }
          } else {
            reply = ReplyErr(seq, "invalid_request", "unknown helper command");
          }
        } catch (Exception ex) {
          reply = ReplyErrHeld(seq, "internal", ex.Message);
        }
        WriteLine(reply);
      }
    } catch (Exception ex) {
      WriteLine("{\"type\":\"ready\",\"ok\":false,\"error\":\"" + JsonEscape(ex.Message) + "\"}");
      try { if (fixtureLog != null) { fixtureLog.Flush(); fixtureLog.Dispose(); fixtureLog = null; } } catch { }
      return 2;
    }
  }

  public static int Main(string[] args) {
    return Run(args);
  }
}
}
