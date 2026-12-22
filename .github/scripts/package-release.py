"""Build and validate one release ZIP for the native xxterm updater."""
import os
import re
import stat
import struct
import tomllib
from pathlib import Path
from zipfile import ZIP_DEFLATED, ZipFile

version = tomllib.loads(Path("Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]
assert re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version)
tag = os.environ.get("XXTERM_TAG", "")
assert not tag or tag.removeprefix("v") == version
platform = os.environ["XXTERM_PLATFORM"].removeprefix("xxterm-")
executable = {"windows-x64": "xxterm.exe", "linux-x64": "xxterm", "macos-arm64": "xxterm"}[platform]
binary = Path(os.environ["XXTERM_BINARY"])
assert binary.is_file() and binary.name == executable

with binary.open("rb") as stream:
    header = stream.read(64)
    if platform == "windows-x64":
        assert header.startswith(b"MZ")
        stream.seek(struct.unpack_from("<I", header, 60)[0])
        assert stream.read(6) == b"PE\0\0\x64\x86"
    elif platform == "macos-arm64":
        assert struct.unpack_from("<II", header) == (0xFEEDFACF, 0x0100000C)
    else:
        assert header.startswith(b"\x7fELF\x02\x01")
        assert struct.unpack_from("<H", header, 18)[0] == 62
if platform != "windows-x64":
    assert binary.stat().st_mode & stat.S_IXUSR

notices = [Path("NOTICE.md"), *sorted(Path("vendor").glob("*/LICENSE*")), Path("assets/fonts/NERD_FONTS_LICENSE.txt"), Path("assets/fonts/NERD_FONTS_SYMBOLS_README.md")]
if Path("LICENSE").is_file():
    notices.append(Path("LICENSE"))
out = Path("release-files") / f"xxterm_{version}-{platform}.zip"
out.parent.mkdir(exist_ok=True)
with ZipFile(out, "w", ZIP_DEFLATED, compresslevel=6) as zf:
    zf.write(binary, executable)
    # Ship one notice file, not a separate vendor license directory.
    zf.writestr("THIRD-PARTY-NOTICES.txt", "\n\n".join(
        f"===== {path.as_posix()} =====\n{path.read_text(encoding='utf-8')}"
        for path in notices
    ))
with ZipFile(out) as zf:
    assert zf.namelist()[0] == executable and zf.testzip() is None
    if platform != "windows-x64":
        assert (zf.getinfo(executable).external_attr >> 16) & stat.S_IXUSR
print(out)
