"""Parity test verifying //python:wheel METADATA/entry_points against //python:pyproject.toml."""

import base64
import configparser
import csv
import email.parser
import hashlib
import io
import os
import sys
import tempfile
import tomllib
import unittest
import zipfile

try:
    from bazel.python import wheel_builder
except ImportError:
    import wheel_builder


def _record_hash(data: bytes) -> str:
    digest = hashlib.sha256(data).digest()
    encoded = base64.urlsafe_b64encode(digest).rstrip(b"=").decode("ascii")
    return f"sha256={encoded}"


def _parse_record_csv(record_raw: str) -> dict[str, tuple[str, str]]:
    recorded_entries: dict[str, tuple[str, str]] = {}
    reader = csv.reader(io.StringIO(record_raw, newline=""))
    for row in reader:
        if not row:
            continue
        arcname, digest, size_str = row
        recorded_entries[arcname] = (digest, size_str)
    return recorded_entries


class WheelMetadataParityTest(unittest.TestCase):
    WHEEL_PATH: str = ""
    PYPROJECT_PATH: str = ""

    def _assert_wheel_record_roundtrip(self, wheel_path: str, dist_info: str) -> str:
        with zipfile.ZipFile(wheel_path, "r") as zf:
            names = zf.namelist()
            record_path = f"{dist_info}/RECORD"
            self.assertIn(record_path, names)
            record_raw = zf.read(record_path).decode("utf-8")
            self.assertNotIn("\r\n", record_raw, "RECORD must use LF line endings")
            recorded_entries = _parse_record_csv(record_raw)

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
            return record_raw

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

        self._assert_wheel_record_roundtrip(self.WHEEL_PATH, dist_info)

    def test_wheel_record_csv_quotes_comma_filenames_roundtrip(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            wheel_path = os.path.join(tmpdir, "sample_pkg-0.1.0-py3-none-any.whl")
            wheel_builder.build_wheel(
                output=wheel_path,
                name="sample_pkg",
                version="0.1.0",
                summary="Comma filename roundtrip test",
                requires_python=">=3.10",
                src_entries={
                    "sample_pkg/__init__.py": b"__version__ = '0.1.0'\n",
                    "sample_pkg/data,v1.txt": b"alpha,beta\n",
                    "sample_pkg/sub,dir/file,2.bin": b"\x00\x01\x02\x03",
                },
            )
            record_raw = self._assert_wheel_record_roundtrip(
                wheel_path, "sample_pkg-0.1.0.dist-info"
            )
            self.assertIn('"sample_pkg/data,v1.txt",sha256=', record_raw)
            self.assertIn('"sample_pkg/sub,dir/file,2.bin",sha256=', record_raw)

    def test_cli_file_flag_preserves_equals_in_filenames(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            src_root = os.path.join(tmpdir, "src=tree")
            os.makedirs(os.path.join(src_root, "sub=dir"), exist_ok=True)
            init_src = os.path.join(src_root, "__init__.py")
            eq_src = os.path.join(src_root, "key=val.txt")
            multi_eq_src = os.path.join(src_root, "sub=dir", "a=b=c.ini")
            with open(init_src, "wb") as fh:
                fh.write(b"__version__ = '0.2.0'\n")
            with open(eq_src, "wb") as fh:
                fh.write(b"k=v\n")
            with open(multi_eq_src, "wb") as fh:
                fh.write(b"x=y=z\n")

            wheel_path = os.path.join(tmpdir, "eq_pkg-0.2.0-py3-none-any.whl")
            wheel_builder.main(
                [
                    "--output",
                    wheel_path,
                    "--name",
                    "eq_pkg",
                    "--version",
                    "0.2.0",
                    "--summary",
                    "Equals filename CLI test",
                    "--requires-python",
                    ">=3.10",
                    "--file",
                    "eq_pkg/__init__.py",
                    init_src,
                    "--file",
                    "eq_pkg/key=val.txt",
                    eq_src,
                    "--file",
                    "eq_pkg/sub=dir/a=b=c.ini",
                    multi_eq_src,
                ]
            )

            with zipfile.ZipFile(wheel_path, "r") as zf:
                names = set(zf.namelist())
                self.assertIn("eq_pkg/__init__.py", names)
                self.assertIn("eq_pkg/key=val.txt", names)
                self.assertIn("eq_pkg/sub=dir/a=b=c.ini", names)
                self.assertEqual(zf.read("eq_pkg/key=val.txt"), b"k=v\n")
                self.assertEqual(zf.read("eq_pkg/sub=dir/a=b=c.ini"), b"x=y=z\n")

            self._assert_wheel_record_roundtrip(wheel_path, "eq_pkg-0.2.0.dist-info")

    def test_optional_direct_url_dependencies_emit_space_before_semicolon(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            wheel_path = os.path.join(tmpdir, "url_pkg-0.1.0-py3-none-any.whl")
            wheel_builder.build_wheel(
                output=wheel_path,
                name="url_pkg",
                version="0.1.0",
                summary="Direct URL optional deps test",
                requires_python=">=3.10",
                src_entries={"url_pkg/__init__.py": b""},
                extra_requires_dist=[
                    "feature=dep @ https://example.org/dep.whl",
                    'feature=dep_semi @ https://example.org/path;v=1/dep.whl',
                    'feature=dep_marked[x] @ https://example.org/dep2.whl ; python_version >= "3.11"',
                    'feature=dep_both @ https://example.org/a;b/dep3.whl ; sys_platform == "linux"',
                    'feature=normal>=1.2; sys_platform == "darwin"',
                ],
            )
            with zipfile.ZipFile(wheel_path, "r") as zf:
                metadata_raw = zf.read("url_pkg-0.1.0.dist-info/METADATA").decode("utf-8")
            metadata = email.parser.Parser().parsestr(metadata_raw)
            requires_dist = metadata.get_all("Requires-Dist") or []
            self.assertIn('dep @ https://example.org/dep.whl ; extra == "feature"', requires_dist)
            self.assertIn(
                'dep_semi @ https://example.org/path;v=1/dep.whl ; extra == "feature"',
                requires_dist,
            )
            self.assertIn(
                'dep_marked[x] @ https://example.org/dep2.whl ; (python_version >= "3.11") and extra == "feature"',
                requires_dist,
            )
            self.assertIn(
                'dep_both @ https://example.org/a;b/dep3.whl ; (sys_platform == "linux") and extra == "feature"',
                requires_dist,
            )
            self.assertIn(
                'normal>=1.2; (sys_platform == "darwin") and extra == "feature"',
                requires_dist,
            )

    def test_duplicate_and_dist_info_archive_paths_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            src_a = os.path.join(tmpdir, "a.py")
            src_b = os.path.join(tmpdir, "b.py")
            with open(src_a, "wb") as fh:
                fh.write(b"a = 1\n")
            with open(src_b, "wb") as fh:
                fh.write(b"b = 2\n")
            wheel_path = os.path.join(tmpdir, "dup_pkg-0.1.0-py3-none-any.whl")

            with self.assertRaises(ValueError) as ctx:
                wheel_builder.main(
                    [
                        "--output",
                        wheel_path,
                        "--name",
                        "dup_pkg",
                        "--version",
                        "0.1.0",
                        "--summary",
                        "Dup test",
                        "--requires-python",
                        ">=3.10",
                        "--file",
                        "dup_pkg/mod.py",
                        src_a,
                        "--file",
                        "./dup_pkg//sub/../mod.py",
                        src_b,
                    ]
                )
            msg = str(ctx.exception)
            self.assertIn("dup_pkg/mod.py", msg)
            self.assertIn(src_a, msg)
            self.assertIn(src_b, msg)

            with self.assertRaises(ValueError) as ctx2:
                wheel_builder.build_wheel(
                    output=wheel_path,
                    name="dup_pkg",
                    version="0.1.0",
                    summary="Dup dict test",
                    requires_python=">=3.10",
                    src_entries={
                        "dup_pkg/x.py": b"1",
                        "./dup_pkg//x.py": b"2",
                    },
                )
            self.assertIn("dup_pkg/x.py", str(ctx2.exception))
            self.assertIn("./dup_pkg//x.py", str(ctx2.exception))

            for dist_file in ("METADATA", "WHEEL", "RECORD", "entry_points.txt"):
                with self.assertRaises(ValueError) as ctx3:
                    wheel_builder.main(
                        [
                            "--output",
                            wheel_path,
                            "--name",
                            "dup_pkg",
                            "--version",
                            "0.1.0",
                            "--summary",
                            "Dist-info collision",
                            "--requires-python",
                            ">=3.10",
                            "--entry-points",
                            "[console_scripts]\nfoo = dup_pkg:main\n",
                            "--file",
                            f"./dup_pkg-0.1.0.dist-info/{dist_file}",
                            src_a,
                        ]
                    )
                self.assertIn(f"dup_pkg-0.1.0.dist-info/{dist_file}", str(ctx3.exception))
                self.assertIn(src_a, str(ctx3.exception))


if __name__ == "__main__":
    if len(sys.argv) < 3:
        raise SystemExit(
            f"Usage: {sys.argv[0]} <wheel_path> <pyproject_toml_path> [unittest args...]"
        )
    WheelMetadataParityTest.WHEEL_PATH = sys.argv[1]
    WheelMetadataParityTest.PYPROJECT_PATH = sys.argv[2]
    unittest.main(argv=[sys.argv[0]] + sys.argv[3:])
