#!/usr/bin/env python3
"""Fetch Microsoft's d3dcompiler_47.dll (x64) for shipping next to browsingway-renderer.exe.

ANGLE compiles its HLSL at runtime through d3dcompiler_47.dll. Like Chromium/CEF, the plugin
ships Microsoft's DLL next to libEGL/libGLESv2 instead of relying on the system's copy.

The DLL is a Windows SDK redistributable (Redist\\D3D\\x64). On Windows the build takes it from
the installed SDK; elsewhere the build runs this script, which downloads it from the official
Visual Studio / Windows SDK package feed. Every download is checked against the SHA-256 in
Microsoft's manifest, and the search stops at the first match.

  python3 tools/fetch-d3dcompiler.py            # -> redist/d3dcompiler_47.dll

Unpacking the SDK's .cab files needs 7-Zip (7zz/7z) or cabextract.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import urllib.error
import urllib.request
from collections.abc import Iterator
from pathlib import Path

CHANNEL_URL = "https://aka.ms/vs/17/release/channel"
SDK_PACKAGE = "Win11SDK_10.0.26100"
SDK_MSI = "Installers/Windows SDK for Windows Store Apps Tools-x86_en-us.msi"
DEFAULT_OUT = Path(__file__).resolve().parent.parent / "redist" / "d3dcompiler_47.dll"

IMAGE_FILE_MACHINE_AMD64 = 0x8664
# The version resource stores "OriginalFilename", NUL padding to a 4-byte boundary, then the value.
ORIGINAL_NAME = re.compile(
	"OriginalFilename".encode("utf-16-le") + rb"(?:\x00\x00)+" + "d3dcompiler_47.dll".encode("utf-16-le"), re.IGNORECASE)


class FetchError(Exception):
	pass


# --- pure checks ------------------------------------------------------------------------------

def pe_machine(data: bytes) -> int | None:
	"""The COFF machine type of a PE image, or None if `data` is not one."""
	if len(data) < 0x40 or data[:2] != b"MZ":
		return None
	pe = struct.unpack_from("<I", data, 0x3C)[0]
	if data[pe:pe + 4] != b"PE\0\0":
		return None
	return struct.unpack_from("<H", data, pe + 4)[0]


def is_x64_d3dcompiler(data: bytes) -> bool:
	return pe_machine(data) == IMAGE_FILE_MACHINE_AMD64 and ORIGINAL_NAME.search(data) is not None


def manifest_url(channel: dict) -> str:
	return next(item["payloads"][0]["url"] for item in channel["channelItems"] if item.get("type") == "Manifest")


def sdk_payloads(manifest: dict) -> dict[str, dict]:
	"""Payloads of the SDK package, by file name."""
	package = next(p for p in manifest["packages"] if p.get("id") == SDK_PACKAGE)
	return {payload["fileName"]: payload for payload in package["payloads"]}


def cab_names(msi: bytes) -> list[str]:
	"""The external .cab files an MSI references (their names are 32 hex digits)."""
	return sorted({name.decode() for name in re.findall(rb"[0-9a-f]{32}\.cab", msi)})


# --- I/O --------------------------------------------------------------------------------------

def download(url: str, sha256: str | None = None) -> bytes:
	data = urllib.request.urlopen(url, timeout=120).read()
	if sha256 is not None and hashlib.sha256(data).hexdigest().lower() != sha256.lower():
		raise FetchError(f"checksum mismatch for {url}")
	return data


def download_payload(payload: dict) -> bytes:
	return download(payload["url"], payload["sha256"])


def cab_command(cab: Path, out_dir: Path) -> list[str]:
	for tool in ("7zz", "7z"):
		if shutil.which(tool):
			return [tool, "x", "-y", f"-o{out_dir}", str(cab)]
	if shutil.which("cabextract"):
		return ["cabextract", "-q", "-d", str(out_dir), str(cab)]
	raise FetchError("need 7-Zip (7zz/7z) or cabextract to unpack .cab files")


def files_in_cab(cab: bytes) -> Iterator[bytes]:
	with tempfile.TemporaryDirectory() as tmp:
		path, out_dir = Path(tmp) / "x.cab", Path(tmp) / "out"
		path.write_bytes(cab)
		subprocess.run(cab_command(path, out_dir), check=True, stdout=subprocess.DEVNULL)
		yield from (f.read_bytes() for f in out_dir.rglob("*") if f.is_file())


def d3dcompiler_from_feed() -> bytes:
	payloads = sdk_payloads(json.loads(download(manifest_url(json.loads(download(CHANNEL_URL))))))
	cabs = [payloads[f"Installers/{name}"] for name in cab_names(download_payload(payloads[SDK_MSI]))
		if f"Installers/{name}" in payloads]
	print(f"{SDK_PACKAGE}: searching {len(cabs)} cab(s) for the x64 d3dcompiler_47.dll")
	files = (data for cab in cabs for data in files_in_cab(download_payload(cab)))
	found = next(filter(is_x64_d3dcompiler, files), None)
	if found is None:
		raise FetchError(f"x64 d3dcompiler_47.dll not found in {SDK_PACKAGE}")
	return found


def write_atomically(path: Path, data: bytes) -> None:
	"""Never leaves a truncated DLL behind for the build to ship."""
	path.parent.mkdir(parents=True, exist_ok=True)
	partial = path.with_name(path.name + ".part")
	partial.write_bytes(data)
	os.replace(partial, path)


def main() -> int:
	ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
	ap.add_argument("--out", type=Path, default=DEFAULT_OUT)
	args = ap.parse_args()
	try:
		dll = d3dcompiler_from_feed()
		if not is_x64_d3dcompiler(dll):
			raise FetchError("the file found is not an x64 d3dcompiler_47.dll")
		write_atomically(args.out, dll)
	except (FetchError, urllib.error.URLError, subprocess.CalledProcessError, OSError, KeyError, StopIteration) as error:
		print(f"error: could not fetch d3dcompiler_47.dll: {error!r}", file=sys.stderr)
		return 1
	print(f"wrote {args.out} ({len(dll)} bytes)")
	return 0


if __name__ == "__main__":
	sys.exit(main())
