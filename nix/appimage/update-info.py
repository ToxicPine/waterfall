"""Fill the Type 2 runtime's reserved update section without moving SquashFS.

Adapted from ToxicPine/preform-linux (MIT, see LICENSE).
"""
import sys
from pathlib import Path

from elftools.elf.elffile import ELFFile

source, output, update = sys.argv[1:]
with open(source, "rb") as stream:
    section = ELFFile(stream).get_section_by_name(".upd_info")
    if section is None:
        sys.exit("AppImage runtime has no update section")
    offset, size = section["sh_offset"], section["sh_size"]
    stream.seek(0)
    runtime = bytearray(stream.read())

if runtime[8:11] != b"AI\x02":
    sys.exit("Expected a Type 2 AppImage runtime")
info = update.encode()
if not info or len(info) >= size or any(c in info for c in b"\x00\r\n"):
    sys.exit("Invalid AppImage update information")
runtime[offset : offset + size] = info.ljust(size, b"\x00")
Path(output).write_bytes(runtime)
