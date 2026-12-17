"""Deterministic pure-Python wheel packager (PEP 427) with zero external build dependencies."""

import argparse
import base64
import csv
import hashlib
import io
import os
import zipfile

# Fixed DOS timestamp (1980-01-01 00:00:00) for bit-reproducible wheels.
FIXED_ZIP_DATE_TIME = (1980, 1, 1, 0, 0, 0)


def record_hash(data: bytes) -> str:
    digest = hashlib.sha256(data).digest()
    encoded = base64.urlsafe_b64encode(digest).rstrip(b"=").decode("ascii")
    return f"sha256={encoded}"


def build_record(entries: dict[str, bytes], record_path: str) -> bytes:
    """Serialize PEP 427 RECORD rows as UTF-8 CSV with fixed LF line endings."""
    buf = io.StringIO(newline="")
    writer = csv.writer(buf, lineterminator="\n")
    for arcname in sorted(entries.keys()):
        data = entries[arcname]
        writer.writerow([arcname, record_hash(data), str(len(data))])
    writer.writerow([record_path, "", ""])
    return buf.getvalue().encode("utf-8")


def write_zip_entry(zf: zipfile.ZipFile, arcname: str, data: bytes) -> None:
    zi = zipfile.ZipInfo(arcname, date_time=FIXED_ZIP_DATE_TIME)
    zi.compress_type = zipfile.ZIP_DEFLATED
    zi.external_attr = 0o644 << 16
    zf.writestr(zi, data)


def build_wheel(
    output: str,
    name: str,
    version: str,
    summary: str,
    requires_python: str,
    src_entries: dict[str, bytes],
    requires_dist: list[str] | None = None,
    provides_extra: list[str] | None = None,
    extra_requires_dist: list[str] | None = None,
    entry_points: str = "",
) -> None:
    """Build a deterministic pure-Python wheel from in-memory source entries."""
    dist_info = f"{name}-{version}.dist-info"
    entries: dict[str, bytes] = dict(src_entries)

    metadata_lines = [
        "Metadata-Version: 2.1",
        f"Name: {name}",
        f"Version: {version}",
        f"Summary: {summary}",
        f"Requires-Python: {requires_python}",
    ]
    for dep in requires_dist or []:
        metadata_lines.append(f"Requires-Dist: {dep}")

    provides_extras = list(provides_extra or [])
    extra_deps: list[tuple[str, str]] = []
    for item in extra_requires_dist or []:
        extra, dep = item.split("=", 1)
        if extra not in provides_extras:
            provides_extras.append(extra)
        extra_deps.append((extra, dep))
    for extra in sorted(dict.fromkeys(provides_extras)):
        metadata_lines.append(f"Provides-Extra: {extra}")
    for extra, dep in extra_deps:
        if ";" in dep:
            req_part, marker_part = dep.split(";", 1)
            metadata_lines.append(
                f'Requires-Dist: {req_part.strip()}; ({marker_part.strip()}) and extra == "{extra}"'
            )
        else:
            metadata_lines.append(f'Requires-Dist: {dep}; extra == "{extra}"')

    metadata = ("\n".join(metadata_lines) + "\n").encode("utf-8")
    entries[f"{dist_info}/METADATA"] = metadata

    wheel = (
        "Wheel-Version: 1.0\n"
        "Generator: rewind-bazel-wheel\n"
        "Root-Is-Purelib: true\n"
        "Tag: py3-none-any\n"
    ).encode("utf-8")
    entries[f"{dist_info}/WHEEL"] = wheel

    if entry_points:
        entries[f"{dist_info}/entry_points.txt"] = (entry_points.strip() + "\n").encode("utf-8")

    record_path = f"{dist_info}/RECORD"
    entries[record_path] = build_record(entries, record_path)

    os.makedirs(os.path.dirname(os.path.abspath(output)), exist_ok=True)
    with zipfile.ZipFile(output, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        for arcname in sorted(entries.keys()):
            write_zip_entry(zf, arcname, entries[arcname])


def main(argv: list[str] | None = None) -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--output", required=True)
    parser.add_argument("--name", required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--summary", required=True)
    parser.add_argument("--requires-python", required=True)
    parser.add_argument("--requires-dist", action="append", default=[])
    parser.add_argument("--provides-extra", action="append", default=[])
    parser.add_argument("--extra-requires-dist", action="append", default=[], help="extra=requirement")
    parser.add_argument("--entry-points", default="")
    parser.add_argument(
        "--file",
        nargs=2,
        action="append",
        default=[],
        metavar=("ARCNAME", "SRCPATH"),
        help="Archive name and source file path",
    )
    args = parser.parse_args(argv)

    src_entries: dict[str, bytes] = {}
    for arcname, filepath in args.file:
        with open(filepath, "rb") as f:
            src_entries[arcname] = f.read()

    build_wheel(
        output=args.output,
        name=args.name,
        version=args.version,
        summary=args.summary,
        requires_python=args.requires_python,
        src_entries=src_entries,
        requires_dist=args.requires_dist,
        provides_extra=args.provides_extra,
        extra_requires_dist=args.extra_requires_dist,
        entry_points=args.entry_points,
    )


if __name__ == "__main__":
    main()
