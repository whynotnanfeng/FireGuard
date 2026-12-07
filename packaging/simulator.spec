# PyInstaller spec for the standalone stream simulator.
#
# Build:
#     pyinstaller --noconfirm --distpath dist --workpath build\pyinstaller-sim packaging\simulator.spec
#
# Output: dist/FireGuardSimulator/

from pathlib import Path

REPO = Path(SPECPATH).resolve().parent
SIM = REPO / "simulator"
BIN = REPO / "bin"

datas = [(str(SIM / "dashboard.html"), ".")]
if (SIM / "splash.html").exists():
    datas.append((str(SIM / "splash.html"), "."))
if (BIN / "mediamtx.yaml").exists():
    datas.append((str(BIN / "mediamtx.yaml"), "bin"))

binaries = []
# ffprobe 也必须带上：上传视频后要靠它解析分辨率/编码，缺失会让元数据全空。
for name in ("ffmpeg.exe", "ffprobe.exe", "mediamtx.exe"):
    if (BIN / name).exists():
        binaries.append((str(BIN / name), "bin"))

hiddenimports = [
    "uvicorn.logging",
    "uvicorn.loops.auto",
    "uvicorn.protocols.http.auto",
    "uvicorn.protocols.websockets.auto",
    "uvicorn.lifespan.on",
    # main.py tries the package path first and falls back to the flat module.
    "manager",
    "simulator.manager",
]

a = Analysis(
    [str(SIM / "frozen_entry.py")],
    pathex=[str(SIM), str(REPO)],
    binaries=binaries,
    datas=datas,
    hiddenimports=hiddenimports,
    excludes=["tkinter", "matplotlib", "pytest", "onnxruntime", "cv2"],
    noarchive=False,
)

pyz = PYZ(a.pure)

exe = EXE(
    pyz,
    a.scripts,
    [],
    exclude_binaries=True,
    name="FireGuardSimulator",
    # Windowed build: double-clicking must not open a black console window.
    # Use `FireGuardSimulator.exe --console` when live logs are needed.
    console=False,
)

coll = COLLECT(
    exe,
    a.binaries,
    a.datas,
    name="FireGuardSimulator",
)
