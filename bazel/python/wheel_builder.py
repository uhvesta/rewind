"""Deterministic pure-Python wheel packager (PEP 427) with zero external build dependencies."""

import argparse
import base64
import csv
import hashlib
import io
import os
import posixpath
import re
import zipfile

# Fixed DOS timestamp (1980-01-01 00:00:00) for bit-reproducible wheels.
FIXED_ZIP_DATE_TIME = (1980, 1, 1, 0, 0, 0)

_DIRECT_URL_PREFIX_RE = re.compile(
    r"^([A-Za-z0-9](?:[A-Za-z0-9._-]*[A-Za-z0-9])?\s*(?:\[[^\]]*\])?\s*@)\s*(\S+)(.*)$"
)


def normalize_arcname(raw_arcname: str) -> str:
    """Normalize and validate a relative POSIX wheel archive path."""
    cleaned = raw_arcname.replace("\\", "/")
    if not cleaned or cleaned.startswith("/") or cleaned.endswith("/"):
        raise ValueError(
            f"Invalid wheel archive path '{raw_arcname}': must be a relative file path"
        )
    norm = posixpath.normpath(cleaned)
    if norm in ("", ".", "..") or norm.startswith("../") or norm.startswith("/"):
        raise ValueError(
            f"Invalid wheel archive path '{raw_arcname}' (normalized to '{norm}')"
        )
    return norm


def format_extra_requires_dist(extra: str, dep: str) -> str:
    """Format an optional Requires-Dist header value according to PEP 508."""
    stripped = dep.strip()
    url_match = _DIRECT_URL_PREFIX_RE.match(stripped)
    if url_match:
        prefix, url, remainder = url_match.groups()
        req_part = f"{prefix} {url}"
        rest = remainder.lstrip()
        if not rest:
            return f'{req_part} ; extra == "{extra}"'
        if not rest.startswith(";"):
            raise ValueError(
                f"Invalid direct-URL optional dependency '{dep}': expected ';' after URL"
            )
        marker_part = rest[1:].strip()
        if marker_part:
            return f'{req_part} ; ({marker_part}) and extra == "{extra}"'
        return f'{req_part} ; extra == "{extra}"'

    if ";" in stripped:
        req_part, marker_part = stripped.split(";", 1)
        marker_clean = marker_part.strip()
        if marker_clean:
            return f'{req_part.strip()}; ({marker_clean}) and extra == "{extra}"'
        return f'{req_part.strip()}; extra == "{extra}"'
    return f'{stripped}; extra == "{extra}"'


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
    src_sources: dict[str, str] | None = None,
) -> None:
    """Build a deterministic pure-Python wheel from in-memory source entries."""
    dist_info = f"{name}-{version}.dist-info"
    entries: dict[str, bytes] = {}
    entry_sources: dict[str, str] = {}

    for raw_arcname, data in src_entries.items():
        norm_arcname = normalize_arcname(raw_arcname)
        source_label = (src_sources or {}).get(norm_arcname, raw_arcname)
        if norm_arcname in entries:
            raise ValueError(
                f"Duplicate wheel archive path '{norm_arcname}': "
                f"provided by '{entry_sources[norm_arcname]}' and '{source_label}'"
            )
        entries[norm_arcname] = data
        entry_sources[norm_arcname] = source_label

    def set_generated_entry(arcname: str, data: bytes) -> None:
        if arcname in entries:
            raise ValueError(
                f"Duplicate wheel archive path '{arcname}': "
                f"collides between '{entry_sources[arcname]}' and generated '{arcname}'"
            )
        entries[arcname] = data
        entry_sources[arcname] = f"generated:{arcname}"

    metadata_lines = [
        "Metadata-Version: 2.1",
        f"Name: {name}",
        f"Version: {version}",
        f"Summary: {summary}",
        f"Requires-Python: {requires_python}",
    ]
    for dep in requires_dist or []:
        metadata_lines.append(f"Requires-Dist: {dep.strip()}")

    provides_extras = list(provides_extra or [])
    extra_deps: list[tuple[str, str]] = []
    for item in extra_requires_dist or []:
        extra, dep = item.split("=", 1)
        extra = extra.strip()
        if extra not in provides_extras:
            provides_extras.append(extra)
        extra_deps.append((extra, dep))
    for extra in sorted(dict.fromkeys(provides_extras)):
        metadata_lines.append(f"Provides-Extra: {extra}")
    for extra, dep in extra_deps:
        metadata_lines.append(f"Requires-Dist: {format_extra_requires_dist(extra, dep)}")

    metadata = ("\n".join(metadata_lines) + "\n").encode("utf-8")
    set_generated_entry(f"{dist_info}/METADATA", metadata)

    wheel = (
        "Wheel-Version: 1.0\n"
        "Generator: rewind-bazel-wheel\n"
        "Root-Is-Purelib: true\n"
        "Tag: py3-none-any\n"
    ).encode("utf-8")
    set_generated_entry(f"{dist_info}/WHEEL", wheel)

    if entry_points:
        set_generated_entry(
            f"{dist_info}/entry_points.txt",
            (entry_points.strip() + "\n").encode("utf-8"),
        )

    record_path = f"{dist_info}/RECORD"
    if record_path in entries:
        raise ValueError(
            f"Duplicate wheel archive path '{record_path}': "
            f"collides between '{entry_sources[record_path]}' and generated '{record_path}'"
        )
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
    src_sources: dict[str, str] = {}
    for arcname, filepath in args.file:
        norm_arcname = normalize_arcname(arcname)
        if norm_arcname in src_entries:
            raise ValueError(
                f"Duplicate wheel archive path '{norm_arcname}': "
                f"provided by '{src_sources[norm_arcname]}' and '{filepath}'"
            )
        src_sources[norm_arcname] = filepath
        with open(filepath, "rb") as f:
            src_entries[norm_arcname] = f.read()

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
        src_sources=src_sources,
    )


if __name__ == "__main__":
    main()
