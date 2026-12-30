"""Test-only stdlib subprocess harness for the local detector JSONL workers.

Not production code.  Drains stdout/stderr in daemon threads so a noisy child
cannot block on a full pipe and every read can have a caller-owned timeout.
"""
from __future__ import annotations

import json
import queue
import subprocess
import sys
import threading
from pathlib import Path
from typing import Any

TOOLS_DIR = Path(__file__).resolve().parent
FAKE_WORKER = TOOLS_DIR / "fake_detector_worker.py"
REAL_WORKER = TOOLS_DIR / "detector_worker.py"


class HarnessTimeout(TimeoutError):
    pass


class WorkerProcess:
    """A child process with line queues, bounded reads, stderr capture and cleanup."""

    def __init__(
        self,
        script: Path | str,
        args: list[str] | None = None,
        *,
        env: dict[str, str] | None = None,
        cwd: str | None = None,
    ):
        self.argv = [sys.executable, str(script), *(args or [])]
        self.proc = subprocess.Popen(
            self.argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            env=env, cwd=cwd,
        )
        self._lines: "queue.Queue[bytes | None]" = queue.Queue()
        self._stderr_chunks: list[bytes] = []
        self._stdout_thread = threading.Thread(target=self._drain_stdout, daemon=True)
        self._stderr_thread = threading.Thread(target=self._drain_stderr, daemon=True)
        self._stdout_thread.start()
        self._stderr_thread.start()

    @property
    def pid(self) -> int:
        return int(self.proc.pid)

    def _drain_stdout(self) -> None:
        try:
            for line in iter(self.proc.stdout.readline, b""):
                self._lines.put(line)
        finally:
            self._lines.put(None)

    def _drain_stderr(self) -> None:
        try:
            while True:
                chunk = self.proc.stderr.read(4096)
                if not chunk:
                    break
                self._stderr_chunks.append(chunk)
        except Exception:
            pass

    def send_raw(self, data: bytes) -> None:
        assert self.proc.stdin is not None
        self.proc.stdin.write(data)
        self.proc.stdin.flush()

    def send_json(self, obj: dict) -> None:
        self.send_raw(json.dumps(obj, ensure_ascii=False, separators=(",", ":")).encode("utf-8") + b"\n")

    def read_raw_line(self, timeout: float = 10.0) -> bytes | None:
        """Return one stdout line without its terminator, or None on EOF; timeout raises."""
        try:
            line = self._lines.get(timeout=timeout)
        except queue.Empty:
            raise HarnessTimeout(
                f"no stdout line within {timeout}s; exit={self.proc.poll()}; stderr={self.stderr_text()[-500:]!r}"
            ) from None
        if line is None:
            return None
        return line.rstrip(b"\r\n")

    def read_json(self, timeout: float = 10.0) -> dict:
        line = self.read_raw_line(timeout=timeout)
        if line is None:
            raise EOFError(f"worker stdout EOF; exit={self.proc.poll()}; stderr={self.stderr_text()[-500:]!r}")
        return json.loads(line.decode("utf-8"))

    def stderr_text(self) -> str:
        return b"".join(self._stderr_chunks).decode("utf-8", "replace")

    def close_stdin(self) -> None:
        if self.proc.stdin is not None and not self.proc.stdin.closed:
            try:
                self.proc.stdin.close()
            except OSError:
                pass

    def wait(self, timeout: float = 10.0) -> int:
        try:
            code = self.proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            raise HarnessTimeout(f"worker pid {self.pid} did not exit within {timeout}s") from None
        self._stderr_thread.join(timeout=0.5)
        return int(code)

    def terminate(self, timeout: float = 5.0) -> None:
        if self.proc.poll() is None:
            try:
                self.proc.terminate()
            except OSError:
                pass
            try:
                self.proc.wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                try:
                    self.proc.kill()
                except OSError:
                    pass
                try:
                    self.proc.wait(timeout=timeout)
                except subprocess.TimeoutExpired:
                    pass
        self.close_stdin()

    def cleanup(self) -> None:
        self.terminate()
        for stream in (self.proc.stdout, self.proc.stderr):
            if stream is not None and not stream.closed:
                try:
                    stream.close()
                except OSError:
                    pass

    def __enter__(self) -> "WorkerProcess":
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.cleanup()
