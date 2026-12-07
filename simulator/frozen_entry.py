"""Entry point for the packaged stream simulator.

The simulator is a standalone acceptance/demo tool. It shares no code with the
detection backend beyond this repository; the only contract is the RTSP URL it
publishes.

The packaged build is a Windows GUI binary: double-clicking must not open a
console window, it should open the browser instead. Diagnostics live in
``<data>/logs/simulator.log``; pass ``--console`` to watch them live.
"""

import multiprocessing
import os
import sys
import threading
import traceback
from pathlib import Path


def _default_data_dir() -> None:
    if not getattr(sys, "frozen", False) or os.getenv("SIMULATOR_DATA_DIR"):
        return
    # Portable folders keep data next to the executable; installed copies go to
    # ProgramData so the install directory can stay read-only.
    exe_dir = Path(sys.executable).resolve().parent
    if (exe_dir / "portable.txt").is_file():
        os.environ["SIMULATOR_DATA_DIR"] = str(exe_dir / "data")
        return
    program_data = os.getenv("ProgramData", r"C:\ProgramData")
    os.environ["SIMULATOR_DATA_DIR"] = os.path.join(
        program_data, "FireGuardSimulator", "data"
    )


def _open_when_ready(url: str, timeout: float = 90.0) -> None:
    """Open the browser only after the server is actually accepting requests."""
    import time
    import urllib.error
    import urllib.request
    import webbrowser

    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            urllib.request.urlopen(url, timeout=1.0).close()
            break
        except urllib.error.HTTPError:
            break  # server is up; it just returned an error status
        except Exception:
            time.sleep(0.5)
    webbrowser.open(url)


def _splash_path() -> Path | None:
    """Locate the bundled startup page in source and frozen layouts."""
    base = Path(getattr(sys, "_MEIPASS", Path(__file__).resolve().parent))
    candidate = base / "splash.html"
    return candidate if candidate.exists() else None


def _attach_console() -> None:
    """Attach to the launching console (or allocate one) for `--console`."""
    if not getattr(sys, "frozen", False):
        return
    import ctypes

    ATTACH_PARENT_PROCESS = -1
    kernel32 = ctypes.windll.kernel32
    if not kernel32.AttachConsole(ATTACH_PARENT_PROCESS):
        kernel32.AllocConsole()
    sys.stdout = open("CONOUT$", "w", encoding="utf-8", buffering=1)
    sys.stderr = open("CONOUT$", "w", encoding="utf-8", buffering=1)


def _ensure_streams() -> None:
    """Windowed builds have no stdout/stderr; uvicorn calls isatty() on them.

    Leaving them as ``None`` makes uvicorn crash during config setup, before any
    log file is written, which looks like "double-click, nothing happens".
    """
    if sys.stdout is None:
        sys.stdout = open(os.devnull, "w", encoding="utf-8")
    if sys.stderr is None:
        sys.stderr = open(os.devnull, "w", encoding="utf-8")


def _has_console() -> bool:
    if not getattr(sys, "frozen", False):
        return True
    import ctypes

    return ctypes.windll.kernel32.GetConsoleWindow() != 0


def _notify(title: str, message: str) -> None:
    """Show a message box when there is no console to print to."""
    if not _has_console():
        import ctypes

        ctypes.windll.user32.MessageBoxW(0, message, title, 0x10)
    else:
        print(f"{title}: {message}", file=sys.stderr)


def _running_instance(port: int) -> bool:
    """True when the port is already serving this simulator (repeat double-click)."""
    import json
    import urllib.error
    import urllib.request

    try:
        with urllib.request.urlopen(f"http://127.0.0.1:{port}/health", timeout=1.0) as resp:
            data = json.loads(resp.read().decode("utf-8"))
            return data.get("app") == "Stream Simulator"
    except urllib.error.HTTPError:
        return False
    except Exception:
        return False


def _crash_file() -> Path:
    base = Path(
        os.environ.get(
            "SIMULATOR_DATA_DIR",
            str(Path(sys.executable).resolve().parent / "data"),
        )
    )
    target = base / "logs" / "crash.log"
    target.parent.mkdir(parents=True, exist_ok=True)
    return target


def _write_crash(text: str) -> None:
    try:
        with open(_crash_file(), "a", encoding="utf-8") as handle:
            handle.write(text)
            handle.write("\n")
    except Exception:
        pass


def _install_crash_log() -> None:
    """Persist uncaught exceptions to a file: windowed builds have no console."""

    def hook(exc_type, exc, tb):
        import traceback

        _write_crash("".join(traceback.format_exception(exc_type, exc, tb)))

    sys.excepthook = hook


def _install_job_object() -> None:
    """主进程退出（含被强杀）时连带结束 FFmpeg/MediaMTX，避免子进程残留锁目录。

    检测端在 Rust 里用了同一个机制（KILL_ON_JOB_CLOSE）；模拟器没有 Job 时会
    出现"关掉模拟器后 mediamtx 还在跑、文件夹删不掉"。
    """
    if os.name != "nt" or not getattr(sys, "frozen", False):
        return
    import ctypes
    from ctypes import wintypes

    class BasicLimit(ctypes.Structure):
        _fields_ = [
            ("PerProcessUserTimeLimit", ctypes.c_int64),
            ("PerJobUserTimeLimit", ctypes.c_int64),
            ("LimitFlags", wintypes.DWORD),
            ("MinimumWorkingSetSize", ctypes.c_size_t),
            ("MaximumWorkingSetSize", ctypes.c_size_t),
            ("ActiveProcessLimit", wintypes.DWORD),
            ("Affinity", ctypes.c_size_t),
            ("PriorityClass", wintypes.DWORD),
            ("SchedulingClass", wintypes.DWORD),
        ]

    class IoCounters(ctypes.Structure):
        _fields_ = [
            ("ReadOperationCount", ctypes.c_uint64),
            ("WriteOperationCount", ctypes.c_uint64),
            ("OtherOperationCount", ctypes.c_uint64),
            ("ReadTransferCount", ctypes.c_uint64),
            ("WriteTransferCount", ctypes.c_uint64),
            ("OtherTransferCount", ctypes.c_uint64),
        ]

    class ExtendedLimit(ctypes.Structure):
        _fields_ = [
            ("BasicLimitInformation", BasicLimit),
            ("IoInfo", IoCounters),
            ("ProcessMemoryLimit", ctypes.c_size_t),
            ("JobMemoryLimit", ctypes.c_size_t),
            ("PeakProcessMemoryUsed", ctypes.c_size_t),
            ("PeakJobMemoryUsed", ctypes.c_size_t),
        ]

    try:
        kernel32 = ctypes.windll.kernel32
        job = kernel32.CreateJobObjectW(None, None)
        if not job:
            return
        info = ExtendedLimit()
        info.BasicLimitInformation.LimitFlags = 0x2000  # KILL_ON_JOB_CLOSE
        kernel32.SetInformationJobObject(
            job, 9, ctypes.byref(info), ctypes.sizeof(info)
        )
        kernel32.AssignProcessToJobObject(job, kernel32.GetCurrentProcess())
        # 句柄必须活到进程结束，否则 Job 提前关闭。
        globals()["_job_handle"] = job
    except Exception:
        pass


def _verify_bundle() -> bool:
    """与检测端一致：安装目录不完整时直接说清楚缺什么，而不是静默降级。"""
    if not getattr(sys, "frozen", False):
        return True
    base = Path(getattr(sys, "_MEIPASS", Path(sys.executable).resolve().parent))
    missing = [
        name
        for name in ("ffmpeg.exe", "ffprobe.exe", "mediamtx.exe")
        if not (base / "bin" / name).is_file()
    ]
    if not missing:
        return True
    _notify(
        "FireGuard 模拟器启动失败",
        "程序目录不完整，缺少：\n\n"
        + "\n".join(missing)
        + "\n\n请重新完整解压安装包（不要只复制 exe）。",
    )
    return False


def _pid_file() -> Path:
    base = Path(
        os.environ.get(
            "SIMULATOR_DATA_DIR",
            str(Path(sys.executable).resolve().parent / "data"),
        )
    )
    return base / "fireguardsim.pid"


def _stop_instance() -> None:
    """`FireGuardSimulator.exe stop`：与检测端的 `FireGuard.exe stop` 对齐。"""
    import subprocess

    pid_file = _pid_file()
    pid = pid_file.read_text(encoding="utf-8").strip() if pid_file.is_file() else ""
    if not pid:
        _notify("FireGuard 模拟器", "FireGuard 模拟器未在运行")
        return
    try:
        subprocess.run(
            ["taskkill", "/PID", pid, "/T", "/F"],
            capture_output=True,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )
    except Exception:
        pass
    try:
        pid_file.unlink()
    except Exception:
        pass
    _notify("FireGuard 模拟器", f"已停止 FireGuard 模拟器（pid={pid}）")


def main() -> int:
    multiprocessing.freeze_support()
    if os.getenv("SIMULATOR_NO_JOB") != "1":
        _install_job_object()
    _install_crash_log()
    _default_data_dir()

    if not _verify_bundle():
        return 1

    args = sys.argv[1:]
    if "--console" in args:
        _attach_console()
    # 必须在导入 main 之前设置：main 在模块加载时读取该开关。
    if "--keep-alive" in args:
        os.environ["SIMULATOR_KEEP_ALIVE"] = "1"
    _ensure_streams()

    # 与检测端一致：允许用 `FireGuardSimulator.exe stop` 显式停止后台实例。
    if "stop" in args:
        _stop_instance()
        return 0

    host = os.getenv("SIMULATOR_HOST", "127.0.0.1")
    port = int(os.getenv("SIMULATOR_PORT", "8001"))
    url = f"http://127.0.0.1:{port}"

    # Repeat double-click: reuse the running instance instead of failing on bind.
    if _running_instance(port):
        _open_when_ready(url, timeout=5.0)
        return 0

    # Default to opening the browser (double-click UX); scripts pass --no-open.
    if "--no-open" not in args:
        splash = _splash_path()
        if splash:
            # Show progress immediately, before importing the app modules.
            import webbrowser

            webbrowser.open(f"{splash.as_uri()}?port={port}")
        else:
            threading.Thread(target=_open_when_ready, args=(url,), daemon=True).start()

    try:
        import uvicorn

        from main import app

        uvicorn.run(app, host=host, port=port, log_level="info", workers=1)
    except SystemExit:
        raise
    except Exception:
        detail = traceback.format_exc()
        _write_crash(detail)
        _notify(
            "FireGuard 模拟器启动失败",
            f"{detail}\n\n端口 {port} 若被占用，可设置环境变量 SIMULATOR_PORT 换一个端口。",
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
