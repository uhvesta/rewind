"""Deterministic pure-Python wheel packager (PEP 427) with zero external build dependencies."""

import argparse
import base64
import hashlib
import os
import zipfile

# Fixed DOS timestamp (1980-01-01 00:00:00) for bit-reproducible wheels.
FIXED_ZIP_DATE_TIME = (1980, 1, 1, 0, 0, 0)


def record_hash(data: bytes) -> str:
    digest = hashlib.sha256(data).digest()
    encoded = base64.urlsafe_b64encode(digest).rstrip(b"=").decode("ascii")
    return f"sha256={encoded}"


def write_zip_entry(zf: zipfile.ZipFile, arcname: str, data: bytes) -> None:
    zi = zipfile.ZipInfo(arcname, date_time=FIXED_ZIP_DATE_TIME)
    zi.compress_type = zipfile.ZIP_DEFLATED
    zi.external_attr = 0o644 << 16
    zf.writestr(zi, data)


def main() -> None:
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
    parser.add_argument("--src", action="append", default=[], help="arcname=filepath")
    args = parser.parse_args()

    dist_info = f"{args.name}-{args.version}.dist-info"
    entries: dict[str, bytes] = {}

    for item in args.src:
        arcname, filepath = item.split("=", 1)
        with open(filepath, "rb") as f:
            entries[arcname] = f.read()

    metadata_lines = [
        "Metadata-Version: 2.1",
        f"Name: {args.name}",
        f"Version: {args.version}",
        f"Summary: {args.summary}",
        f"Requires-Python: {args.requires_python}",
    ]
    for dep in args.requires_dist:
        metadata_lines.append(f"Requires-Dist: {dep}")

    provides_extras = list(args.provides_extra)
    extra_deps: list[tuple[str, str]] = []
    for item in args.extra_requires_dist:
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

    if args.entry_points:
        entries[f"{dist_info}/entry_points.txt"] = (args.entry_points.strip() + "\n").encode("utf-8")

    record_lines = []
    for arcname in sorted(entries.keys()):
        data = entries[arcname]
        record_lines.append(f"{arcname},{record_hash(data)},{len(data)}")
    record_path = f"{dist_info}/RECORD"
    record_lines.append(f"{record_path},,")
    entries[record_path] = ("\n".join(record_lines) + "\n").encode("utf-8")

    os.makedirs(os.path.dirname(os.path.abspath(args.output)), exist_ok=True)
    with zipfile.ZipFile(args.output, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        for arcname in sorted(entries.keys()):
            write_zip_entry(zf, arcname, entries[arcname])


if __name__ == "__main__":
    main()
