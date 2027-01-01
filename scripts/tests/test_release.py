import importlib.util
import json
from pathlib import Path
import struct
import tempfile
import unittest
from unittest.mock import patch
import zipfile

MODULE = Path(__file__).resolve().parents[1] / "package-release.py"
SPEC = importlib.util.spec_from_file_location("bloader_release", MODULE)
release = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(release)
VERSION = release.cargo_version()


def pe(arch, dll, chpe=0):
    data = bytearray(1024)
    data[:2] = b"MZ"
    struct.pack_into("<I", data, 60, 128)
    data[128:132] = b"PE\0\0"
    struct.pack_into("<HH", data, 132, release.ARCHITECTURES[arch][1], 1)
    struct.pack_into("<HHH", data, 148, 240, 0x2002 if dll else 2, 0x20b)
    optional = 152
    section = optional + 240
    struct.pack_into("<I", data, optional + 108, 16)
    struct.pack_into("<II", data, optional + 192, 0x1000, 208)
    struct.pack_into("<III", data, section + 12, 0x1000, 512, 512)
    struct.pack_into("<I", data, 512, 208)
    struct.pack_into("<Q", data, 712, chpe)
    return bytes(data)


def samples(arch):
    return {release.FILES[0]: pe(arch, True), release.FILES[1]: pe(arch, False)}


def raw_manifest(arch, binaries):
    return json.dumps(release.make_manifest(VERSION, arch, binaries, "test"),
                      separators=(",", ":")).encode("utf-8")


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        # Structural fixtures contain no resources. Real packages verify
        # version resources with pefile; do not execute generated PE fixtures.
        self.mock_version = patch.object(release, "verify_version", return_value=(0, 2, 136, 0))
        self.mock_version.start()
        self.addCleanup(self.mock_version.stop)

    def test_names_and_canonical_semver(self):
        self.assertEqual(release.asset_names("0.2.136", "x64")["zst"],
                         "BLoader-v0.2.136.windows.x64.zst")
        self.assertEqual(release.asset_names("0.2.136", "arm64")["zip"],
                         "BLoader-v0.2.136.windows.arm64.zip")
        for version in ["v0.2.136", "0.02.136", "0.2.136.0", "0.2.136-dev", "../0.2.136", "65536.0.0"]:
            with self.assertRaises(ValueError):
                release.version_tuple(version)

    def test_machine_kind_and_hybrid_bounds(self):
        for arch, other in [("x64", "arm64"), ("arm64", "x64")]:
            release.verify_pe(pe(arch, True), arch, True, VERSION)
            release.verify_pe(pe(arch, False), arch, False, VERSION)
            for image in [pe(other, True), pe(arch, False), pe(arch, True, chpe=1),
                          pe(arch, True)[:719]]:
                with self.assertRaises(ValueError):
                    release.verify_pe(image, arch, True, VERSION)
            for machine in (0xA641, 0xA64E):
                data = bytearray(pe(arch, True))
                struct.pack_into("<H", data, 132, machine)
                with self.assertRaises(ValueError):
                    release.verify_pe(data, arch, True, VERSION)
            data = bytearray(pe(arch, True))
            struct.pack_into("<H", data, 134, 97)
            with self.assertRaises(ValueError):
                release.verify_pe(data, arch, True, VERSION)

    def test_version_requires_real_resource(self):
        self.mock_version.stop()
        with self.assertRaises(ValueError):
            release.verify_pe(pe("x64", True), "x64", True, VERSION)

    def test_payload_exact_order_and_lengths(self):
        for arch in release.ARCHITECTURES:
            binaries = samples(arch)
            raw = raw_manifest(arch, binaries)
            payload = release.encode_payload(raw, binaries)
            self.assertEqual(payload[:8], b"BLOADER1")
            self.assertEqual(struct.unpack_from("<I", payload, 8)[0], len(raw))
            self.assertEqual(release.decode_payload(payload, VERSION, arch, "test"), (raw, binaries))
            for bad in (payload[:-1], payload + b"\0", b"X" + payload[1:], payload[:8]+struct.pack("<I", 65537)+payload[12:]):
                with self.assertRaises(ValueError):
                    release.decode_payload(bad, VERSION, arch)
            swapped = release.encode_payload(raw, {release.FILES[0]: binaries[release.FILES[1]],
                                                   release.FILES[1]: binaries[release.FILES[0]]})
            with self.assertRaises(ValueError):
                release.decode_payload(swapped, VERSION, arch)

    def test_manifest_rejects_wrong_metadata_and_duplicate_fields(self):
        raw = raw_manifest("x64", samples("x64"))
        for version, arch, source in [(VERSION, "arm64", "test"), ("0.0.1", "x64", "test"),
                                      (VERSION, "x64", "other")]:
            with self.assertRaises(ValueError):
                release.validate_manifest(raw, version, arch, source)
        for key, value in (("size", True), ("size", 0), ("size", release.MAX_BINARY + 1),
                           ("sha256", "A" * 64), ("sha256", "0" * 63)):
            obj = json.loads(raw)
            obj["files"][release.FILES[0]][key] = value
            with self.assertRaises(ValueError):
                release.validate_manifest(json.dumps(obj).encode(), VERSION, "x64")
        obj = json.loads(raw)
        obj["files"]["../escape.dll"] = obj["files"][release.FILES[0]]
        with self.assertRaises(ValueError):
            release.validate_manifest(json.dumps(obj).encode(), VERSION, "x64")
        with self.assertRaises(ValueError):
            release.validate_manifest(raw.replace(b'"name":"BLoader"', b'"name":"bad","name":"BLoader"'),
                                      VERSION, "x64")

    def test_zstd_frame_refuses_corruption_trailing_and_concat(self):
        binaries = samples("arm64")
        raw = raw_manifest("arm64", binaries)
        payload = release.encode_payload(raw, binaries)
        compressed = release.zstandard.ZstdCompressor(write_checksum=True, write_content_size=True).compress(payload)
        self.assertEqual(release.decompress_update(compressed), payload)
        for bad in (compressed[:-1], compressed + compressed, compressed + b"tail",
                    release.zstandard.ZstdCompressor(write_checksum=False).compress(payload)):
            with self.assertRaises(ValueError):
                release.decompress_update(bad)

    def test_package_both_architectures_and_verify_sidecar(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            destination = root / "dist"
            for arch in release.ARCHITECTURES:
                sample = samples(arch)
                dll, logger = root / "BLoader.dll", root / "BLoaderCrashLogger.exe"
                dll.write_bytes(sample[release.FILES[0]])
                logger.write_bytes(sample[release.FILES[1]])
                release.package(dll, logger, destination, VERSION, arch, "test")
                release.verify_archives(destination, VERSION, arch, "test")
            self.assertEqual(len(list(destination.iterdir())), 8)
            with self.assertRaises(ValueError):
                release.package(dll, logger, destination, VERSION, "arm64", "test")
            path = destination / release.asset_names(VERSION, "x64")["zst"]
            saved = path.read_bytes()
            path.write_bytes(saved + b"bad")
            with self.assertRaises(ValueError):
                release.verify_archives(destination, VERSION, "x64")
            release.write_checksum(path)
            with self.assertRaises(ValueError):
                release.verify_archives(destination, VERSION, "x64")
            path.write_bytes(saved)
            release.write_checksum(path)
            zip_path = destination / release.asset_names(VERSION, "x64")["zip"]
            with zipfile.ZipFile(zip_path, "a") as archive:
                archive.writestr("../escape", "bad")
            release.write_checksum(zip_path)
            with self.assertRaises(ValueError):
                release.verify_archives(destination, VERSION, "x64")


if __name__ == "__main__":
    unittest.main()
