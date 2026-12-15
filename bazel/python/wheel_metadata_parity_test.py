"""Parity test verifying //python:wheel METADATA/entry_points against //python:pyproject.toml."""

import base64
import configparser
import email.parser
import hashlib
import os
import sys
import tomllib
import unittest
import zipfile


def _record_hash(data: bytes) -> str:
    digest = hashlib.sha256(data).digest()
    encoded = base64.urlsafe_b64encode(digest).rstrip(b"=").decode("ascii")
    return f"sha256={encoded}"


class WheelMetadataParityTest(unittest.TestCase):
    WHEEL_PATH: str = ""
    PYPROJECT_PATH: str = ""

    def test_wheel_metadata_matches_pyproject_toml(self) -> None:
        self.assertTrue(os.path.isfile(self.WHEEL_PATH), f"Missing wheel: {self.WHEEL_PATH}")
        self.assertTrue(
            os.path.isfile(self.PYPROJECT_PATH),
            f"Missing pyproject.toml: {self.PYPROJECT_PATH}",
        )

        with open(self.PYPROJECT_PATH, "rb") as fh:
            pyproject = tomllib.load(fh)
        project = pyproject["project"]

        dist_info = f"{project['name']}-{project['version']}.dist-info"
        with zipfile.ZipFile(self.WHEEL_PATH, "r") as zf:
            names = zf.namelist()
            self.assertIn(f"{dist_info}/METADATA", names)
            self.assertIn(f"{dist_info}/WHEEL", names)
            self.assertIn(f"{dist_info}/RECORD", names)
            self.assertIn("rewindpy/__init__.py", names)
            self.assertIn("rewindpy/pytest_plugin.py", names)

            metadata_raw = zf.read(f"{dist_info}/METADATA").decode("utf-8")
            metadata = email.parser.Parser().parsestr(metadata_raw)

            self.assertEqual(metadata["Name"], project["name"])
            self.assertEqual(metadata["Version"], project["version"])
            self.assertEqual(metadata["Summary"], project["description"])
            self.assertEqual(metadata["Requires-Python"], project["requires-python"])

            # Verify base dependencies and optional-dependencies extras.
            requires_dist = metadata.get_all("Requires-Dist") or []
            provides_extra = metadata.get_all("Provides-Extra") or []

            expected_base_deps = list(project.get("dependencies", []))
            actual_base_deps = [r for r in requires_dist if "extra ==" not in r]
            self.assertEqual(actual_base_deps, expected_base_deps)

            optional_deps = project.get("optional-dependencies", {})
            self.assertEqual(sorted(provides_extra), sorted(optional_deps.keys()))
            for extra, deps in optional_deps.items():
                for dep in deps:
                    if ";" in dep:
                        req_part, marker_part = dep.split(";", 1)
                        expected_req = (
                            f'{req_part.strip()}; ({marker_part.strip()}) and extra == "{extra}"'
                        )
                    else:
                        expected_req = f'{dep}; extra == "{extra}"'
                    self.assertIn(
                        expected_req,
                        requires_dist,
                        f"Missing optional dependency '{expected_req}' in METADATA:\n{metadata_raw}",
                    )

            # Specifically assert pytest extra parity expected by AB-GBN-08.
            self.assertIn("pytest", provides_extra)
            self.assertIn('pytest>=8.0; extra == "pytest"', requires_dist)

            # Verify entry points parity.
            expected_eps = project.get("entry-points", {})
            if expected_eps:
                self.assertIn(f"{dist_info}/entry_points.txt", names)
                ep_raw = zf.read(f"{dist_info}/entry_points.txt").decode("utf-8")
                cp = configparser.ConfigParser()
                cp.optionxform = str  # preserve case
                cp.read_string(ep_raw)
                actual_eps = {sec: dict(cp.items(sec)) for sec in cp.sections()}
                self.assertEqual(actual_eps, expected_eps)

            # Verify WHEEL and RECORD integrity.
            wheel_raw = zf.read(f"{dist_info}/WHEEL").decode("utf-8")
            self.assertIn("Root-Is-Purelib: true\n", wheel_raw)
            self.assertIn("Tag: py3-none-any\n", wheel_raw)

            record_path = f"{dist_info}/RECORD"
            record_lines = [
                line for line in zf.read(record_path).decode("utf-8").splitlines() if line.strip()
            ]
            recorded_entries: dict[str, tuple[str, str]] = {}
            for line in record_lines:
                arcname, digest, size_str = line.split(",", 2)
                recorded_entries[arcname] = (digest, size_str)

            self.assertEqual(set(recorded_entries.keys()), set(names))
            self.assertEqual(recorded_entries[record_path], ("", ""))
            for arcname in names:
                if arcname == record_path:
                    continue
                data = zf.read(arcname)
                self.assertEqual(
                    recorded_entries[arcname],
                    (_record_hash(data), str(len(data))),
                    f"RECORD mismatch for {arcname}",
                )


if __name__ == "__main__":
    if len(sys.argv) < 3:
        raise SystemExit(
            f"Usage: {sys.argv[0]} <wheel_path> <pyproject_toml_path> [unittest args...]"
        )
    WheelMetadataParityTest.WHEEL_PATH = sys.argv[1]
    WheelMetadataParityTest.PYPROJECT_PATH = sys.argv[2]
    unittest.main(argv=[sys.argv[0]] + sys.argv[3:])
