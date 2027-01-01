"""Assemble and verify BLoader's architecture-specific developer ZIP and updater ZST.

The updater is a single zstd frame containing BLOADER1, u32 manifest size,
exact UTF-8 JSON, DLL bytes, crash logger bytes. No archive paths are decoded.
All verification is static; neither executable nor DLL is loaded.
"""
import argparse
import datetime
import hashlib
import io
import json
import os
from pathlib import Path
import re
import struct
import tempfile
import tomllib
import zipfile

import pefile
import zstandard

ROOT = Path(__file__).resolve().parent.parent
ARCHITECTURES = {"x64": ("x86_64-pc-windows-msvc", 0x8664),
                 "arm64": ("aarch64-pc-windows-msvc", 0xAA64)}
FILES = ("BLoader.dll", "BLoaderCrashLogger.exe")
DOCS = ("README.md", "LICENSE", "CHANGELOG.md", "THIRD_PARTY_NOTICES.md")
MAGIC = b"BLOADER1"
MAX_MANIFEST = 64 * 1024
MAX_BINARY = 64 * 1024 * 1024
MAX_PAYLOAD = len(MAGIC) + 4 + MAX_MANIFEST + 2 * MAX_BINARY
MAX_ARCHIVE = MAX_PAYLOAD + 2 * 1024 * 1024
SEMVER = r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
SHA = r"[0-9a-f]{64}"


def version_tuple(version):
    if not isinstance(version, str) or not re.fullmatch(SEMVER, version):
        raise ValueError(f"noncanonical release version: {version!r}")
    values = tuple(map(int, version.split(".")))
    if any(value > 65535 for value in values):
        raise ValueError("release version cannot be represented in Windows version resource")
    return (*values, 0)


def cargo_version():
    version = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]
    version_tuple(version)
    return version


def asset_names(version, arch):
    version_tuple(version)
    if arch not in ARCHITECTURES:
        raise ValueError(f"unsupported release architecture: {arch}")
    stem = f"BLoader-v{version}.windows.{arch}"
    return {kind: f"{stem}.{kind}" for kind in ("zst", "zip")}


def sha(data):
    return hashlib.sha256(data).hexdigest()


def digest(path):
    with path.open("rb") as handle:
        return hashlib.file_digest(handle, "sha256").hexdigest()


def read_bounded(path, max_bytes):
    with path.open("rb") as handle:
        data = handle.read(max_bytes + 1)
    if not data or len(data) > max_bytes:
        raise ValueError(f"invalid file size: {path}")
    return data


def verify_pe(data, arch, dll, version):
    """Match launcher PE bounds and reject explicit/known CHPE hybrids.

    This is a conservative check, not a complete ARM64X decoder.
    """
    length = len(data)
    if length < 64 or data[:2] != b"MZ":
        raise ValueError("not a DOS/PE executable")
    offset, = struct.unpack_from("<I", data, 60)
    if offset < 64 or offset + 24 > length or data[offset:offset+4] != b"PE\0\0":
        raise ValueError("invalid PE header")
    machine, sections = struct.unpack_from("<HH", data, offset + 4)
    optional_size, characteristics = struct.unpack_from("<HH", data, offset + 20)
    table = offset + 24 + optional_size
    if (not 1 <= sections <= 96 or not 112 <= optional_size <= 4096
            or table + sections * 40 > length or not characteristics & 2
            or bool(characteristics & 0x2000) != dll):
        raise ValueError("invalid PE structure or image kind")
    optional = data[offset + 24:table]
    if struct.unpack_from("<H", optional)[0] != 0x20B:
        raise ValueError("expected PE32+")
    if machine in (0xA641, 0xA64E):
        raise ValueError("hybrid ARM64EC/ARM64X is not a native release")
    if machine != ARCHITECTURES[arch][1]:
        raise ValueError(f"PE machine mismatch for {arch}: {machine:#06x}")
    if optional_size >= 200 and struct.unpack_from("<I", optional, 108)[0] > 10:
        rva, directory_size = struct.unpack_from("<II", optional, 192)
        if rva and directory_size >= 208:
            config_offset = None
            for index in range(sections):
                address, raw_size, raw_start = struct.unpack_from("<III", data, table + index * 40 + 12)
                delta = rva - address
                if delta >= 0 and delta + 208 <= raw_size and raw_start + delta + 208 <= length:
                    config_offset = raw_start + delta
            if config_offset is None:
                raise ValueError("invalid PE load-config RVA")
            if struct.unpack_from("<I", data, config_offset)[0] >= 208:
                if struct.unpack_from("<Q", data, config_offset + 200)[0]:
                    raise ValueError("hybrid CHPE metadata is not a native release")
    return verify_version(data, version if dll else None)


def verify_version(data, expected):
    # Resource extraction only; no DLL load or image execution.
    try:
        with pefile.PE(data=data, fast_load=True) as pe:
            pe.parse_data_directories(directories=[pefile.DIRECTORY_ENTRY["IMAGE_DIRECTORY_ENTRY_RESOURCE"]])
            values = []
            for info in getattr(pe, "VS_FIXEDFILEINFO", []):
                if info.Signature != 0xFEEF04BD:
                    raise ValueError("invalid PE fixed version signature")
                values.append((info.FileVersionMS >> 16, info.FileVersionMS & 0xffff,
                               info.FileVersionLS >> 16, info.FileVersionLS & 0xffff))
            if not values or len(set(values)) != 1 or not any(values[0]):
                raise ValueError("missing or ambiguous PE FileVersion")
            if expected is not None and values[0] != version_tuple(expected):
                raise ValueError(f"DLL FileVersion {values[0]} does not match {expected}.0")
            return values[0]
    except pefile.PEFormatError as error:
        raise ValueError("invalid PE version resource") from error


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate manifest field: {key}")
        result[key] = value
    return result


def validate_manifest(raw, version, arch, expected_source=None):
    if not 0 < len(raw) <= MAX_MANIFEST:
        raise ValueError("manifest size outside contract")
    def reject_constant(value):
        raise ValueError(f"illegal JSON constant: {value}")
    manifest = json.loads(raw.decode("utf-8"), object_pairs_hook=unique_object, parse_constant=reject_constant)
    if not isinstance(manifest, dict) or manifest.get("name") != "BLoader":
        raise ValueError("wrong manifest name")
    if manifest.get("version") != version or manifest.get("target") != ARCHITECTURES[arch][0]:
        raise ValueError("manifest version or target mismatch")
    version_tuple(manifest["version"])
    if expected_source is not None and manifest.get("source_commit") != expected_source:
        raise ValueError("manifest source commit mismatch")
    files = manifest.get("files")
    if not isinstance(files, dict) or set(files) != set(FILES):
        raise ValueError("manifest must list exactly DLL and crash logger")
    for name in FILES:
        item = files[name]
        if (not isinstance(item, dict) or set(item) != {"size", "sha256"}
                or type(item["size"]) is not int or not 0 < item["size"] <= MAX_BINARY
                or not isinstance(item["sha256"], str) or not re.fullmatch(SHA, item["sha256"])):
            raise ValueError(f"invalid size/hash metadata: {name}")
    return manifest


def validate_files(manifest, binaries, version, arch):
    for name in FILES:
        data = binaries[name]
        metadata = manifest["files"][name]
        if len(data) != metadata["size"] or sha(data) != metadata["sha256"]:
            raise ValueError(f"payload size/hash mismatch: {name}")
        verify_pe(data, arch, name.endswith(".dll"), version)


def encode_payload(raw, binaries):
    return MAGIC + struct.pack("<I", len(raw)) + raw + b"".join(binaries[name] for name in FILES)


def decode_payload(payload, version, arch, expected_source=None):
    if len(payload) < 12 or payload[:8] != MAGIC:
        raise ValueError("wrong updater magic")
    manifest_size, = struct.unpack_from("<I", payload, 8)
    if manifest_size > MAX_MANIFEST or manifest_size == 0 or 12 + manifest_size > len(payload):
        raise ValueError("invalid updater manifest length")
    offset = 12 + manifest_size
    raw = payload[12:offset]
    manifest = validate_manifest(raw, version, arch, expected_source)
    binaries = {}
    for name in FILES:
        end = offset + manifest["files"][name]["size"]
        if end > len(payload):
            raise ValueError("truncated updater payload")
        binaries[name] = payload[offset:end]
        offset = end
    if offset != len(payload):
        raise ValueError("trailing bytes after updater payload")
    validate_files(manifest, binaries, version, arch)
    return raw, binaries


def decompress_update(data):
    # Publisher always writes one complete checksummed frame with a declared
    # content size. Reject unknown/oversize frames before allocation, refuse
    # trailing data and concatenated frames.
    try:
        frame_size = zstandard.frame_content_size(data)
        parameters = zstandard.get_frame_parameters(data)
        if (not 12 <= frame_size <= MAX_PAYLOAD or not parameters.has_checksum
                or parameters.window_size > MAX_PAYLOAD):
            raise ValueError("invalid zstd frame size/checksum/window")
        restored = zstandard.ZstdDecompressor().decompress(data, max_output_size=MAX_PAYLOAD, allow_extra_data=False)
        if len(restored) != frame_size:
            raise ValueError("zstd frame length mismatch")
        return restored
    except zstandard.ZstdError as error:
        raise ValueError("invalid zstd updater frame") from error


def sidecar(path):
    return path.with_name(path.name + ".sha256")


def write_checksum(path):
    sidecar(path).write_text(f"{digest(path)}  {path.name}\n", encoding="ascii", newline="\n")


def verify_checksum(path):
    actual = digest(path)
    expected = read_bounded(sidecar(path), 1024).decode("ascii")
    if expected != f"{actual}  {path.name}\n":
        raise ValueError(f"asset sidecar mismatch: {path.name}")


def verify_zip(path, raw, binaries):
    allowed = set(FILES) | {name + ".sha256" for name in FILES} | {"manifest.json"} | set(DOCS)
    expected = set(FILES) | {name + ".sha256" for name in FILES} | {"manifest.json", "README.md", "LICENSE"}
    with zipfile.ZipFile(path) as archive:
        entries = archive.infolist()
        names = {entry.filename for entry in entries}
        if (len(names) != len(entries) or not expected <= names <= allowed
                or any(entry.is_dir() or entry.flag_bits & 1 or entry.file_size > MAX_BINARY for entry in entries)
                or sum(entry.file_size for entry in entries) > MAX_ARCHIVE):
            raise ValueError("invalid developer ZIP layout")
        if archive.read("manifest.json") != raw:
            raise ValueError("ZIP manifest differs from updater")
        for name, data in binaries.items():
            if archive.getinfo(name).file_size != len(data) or archive.read(name) != data:
                raise ValueError(f"ZIP binary differs from updater: {name}")
            if archive.read(name + ".sha256") != f"{sha(data)}  {name}\n".encode("ascii"):
                raise ValueError(f"ZIP checksum mismatch: {name}")
        for name in names & set(DOCS):
            if not archive.read(name):
                raise ValueError(f"empty developer ZIP document: {name}")


def verify_archives(directory, version, arch, expected_source=None):
    assets = {kind: directory / name for kind, name in asset_names(version, arch).items()}
    for path in assets.values():
        if path.stat().st_size > MAX_ARCHIVE:
            raise ValueError(f"oversize release asset: {path.name}")
        verify_checksum(path)
    payload = decompress_update(read_bounded(assets["zst"], MAX_ARCHIVE))
    raw, binaries = decode_payload(payload, version, arch, expected_source)
    verify_zip(assets["zip"], raw, binaries)
    return assets


def make_manifest(version, arch, binaries, source):
    return {
        "name": "BLoader", "version": version, "target": ARCHITECTURES[arch][0],
        "profile": "release", "source_commit": source,
        "workflow_commit": os.getenv("GITHUB_SHA", source),
        "github_run_id": os.getenv("GITHUB_RUN_ID"),
        "built_at_utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "files": {name: {"size": len(data), "sha256": sha(data)} for name, data in binaries.items()},
        "console": {"default_backend": "classic-direct", "terminal_spawn": False,
                    "named_pipe_handshake": False, "shell": False, "rundll32": False,
                    "extra_host_executable": False, "startup_handshake_ms": 0},
        "xuser_bridge": {"platform": "Win32 GDK only",
            "activation": "authenticated BMCBL process-scoped named pipe only",
            "hook": "Microsoft xgameruntime.dll!QueryApiImpl only",
            "without_session": "no hook; official Microsoft XUser remains untouched",
            "signature": "SHA-256 + ECDSA P-256 Xbox proof-of-possession",
            "credential_environment_variables": False},
    }


def package(dll, logger, output, version, arch, source):
    binaries = {FILES[0]: read_bounded(dll, MAX_BINARY), FILES[1]: read_bounded(logger, MAX_BINARY)}
    raw = json.dumps(make_manifest(version, arch, binaries, source),
                     ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    manifest = validate_manifest(raw, version, arch, source)
    validate_files(manifest, binaries, version, arch)
    output.mkdir(parents=True, exist_ok=True)
    names = asset_names(version, arch)
    if any((output / name).exists() or sidecar(output / name).exists() for name in names.values()):
        raise ValueError("release output already exists; choose an empty or different folder")
    # Stage and round-trip verify before moving anything to the final directory.
    with tempfile.TemporaryDirectory(prefix="bloader-release-", dir=output) as tmp:
        staging = Path(tmp)
        assets = {kind: staging / name for kind, name in names.items()}
        payload = encode_payload(raw, binaries)
        assets["zst"].write_bytes(zstandard.ZstdCompressor(level=15, write_checksum=True,
            write_content_size=True).compress(payload))
        with zipfile.ZipFile(assets["zip"], "w", zipfile.ZIP_DEFLATED, compresslevel=9) as archive:
            archive.writestr("manifest.json", raw)
            for name, data in binaries.items():
                archive.writestr(name, data)
                archive.writestr(name + ".sha256", f"{sha(data)}  {name}\n")
            for name in DOCS:
                if (ROOT / name).is_file():
                    archive.write(ROOT / name, name)
        for path in assets.values():
            write_checksum(path)
        verify_archives(staging, version, arch, source)
        for path in assets.values():
            for item in (path, sidecar(path)):
                # Exclusive creation protects existing user files even if
                # another packer raced the initial output check.
                with item.open("rb") as src, (output / item.name).open("xb") as dst:
                    dst.write(src.read())
        for kind, name in names.items():
            path = output / name
            print(f"{kind}: {path} ({path.stat().st_size:,} bytes) SHA-256={digest(path)}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    build = commands.add_parser("package")
    build.add_argument("--dll", type=Path, required=True)
    build.add_argument("--logger", type=Path, required=True)
    build.add_argument("--arch", choices=ARCHITECTURES, required=True)
    build.add_argument("--output", type=Path, required=True)
    build.add_argument("--tag")
    build.add_argument("--source", default=os.getenv("BLOADER_SOURCE_SHA", os.getenv("GITHUB_SHA", "local")))
    verify = commands.add_parser("verify")
    verify.add_argument("--directory", type=Path, required=True)
    verify.add_argument("--tag", required=True)
    verify.add_argument("--source")
    verify.add_argument("--arch", choices=(*ARCHITECTURES, "all"), default="all")
    args = parser.parse_args()
    version = cargo_version()
    if args.tag is not None and args.tag != f"v{version}":
        parser.error("tag does not match canonical Cargo.toml version")
    if args.command == "package":
        package(args.dll, args.logger, args.output, version, args.arch, args.source)
    else:
        arches = ARCHITECTURES if args.arch == "all" else [args.arch]
        expected = {filename + suffix for arch in arches for filename in asset_names(version, arch).values()
                    for suffix in ("", ".sha256")}
        actual = {path.name for path in args.directory.iterdir()}
        if actual != expected:
            raise ValueError(f"release directory differs from exact asset set: {actual ^ expected}")
        for arch in arches:
            assets = verify_archives(args.directory, version, arch, args.source)
            for path in assets.values():
                print(f"Verified {arch}: {path.name} SHA-256={digest(path)}")


if __name__ == "__main__":
    main()
