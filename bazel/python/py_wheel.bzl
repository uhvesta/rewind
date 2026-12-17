"""Deterministic pure-Python wheel Starlark rule."""

_DIST_NAME_CHARS = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._-"
_ALNUM_CHARS = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"
_VERSION_CHARS = _ALNUM_CHARS + "._!+-"

def _normalize_distribution_name(name):
    if not name:
        fail("Invalid wheel distribution name '{}': must not be empty".format(name))
    has_alnum = False
    out = []
    prev_underscore = False
    for i in range(len(name)):
        ch = name[i]
        if ch not in _DIST_NAME_CHARS:
            fail("Invalid wheel distribution name '{}': unsupported character '{}'".format(name, ch))
        if ch in _ALNUM_CHARS:
            has_alnum = True
            out.append(ch.lower())
            prev_underscore = False
        elif not prev_underscore:
            out.append("_")
            prev_underscore = True
    if not has_alnum:
        fail("Invalid wheel distribution name '{}': must contain alphanumeric characters".format(name))
    return "".join(out)

def _normalize_wheel_version(version):
    if not version:
        fail("Invalid wheel version '{}': must not be empty".format(version))
    if ".." in version:
        fail("Invalid wheel version '{}': must not contain '..'".format(version))
    for i in range(len(version)):
        ch = version[i]
        if ch not in _VERSION_CHARS:
            fail("Invalid wheel version '{}': unsupported character '{}'".format(version, ch))
    return version.replace("-", "_")

def _validate_wheel_filename(filename, norm_dist, norm_ver):
    if not filename.endswith(".whl"):
        fail("Invalid wheel filename '{}': must end with '.whl'".format(filename))
    stem = filename[:-4]
    parts = stem.split("-")
    if len(parts) == 5:
        file_dist, file_ver, py_tag, abi_tag, plat_tag = parts
    elif len(parts) == 6:
        file_dist, file_ver, build_tag, py_tag, abi_tag, plat_tag = parts
        if not build_tag or not build_tag[0].isdigit():
            fail("Invalid wheel filename '{}': build tag '{}' must start with a digit".format(filename, build_tag))
    else:
        fail(
            "Invalid wheel filename '{}': expected PEP 427 format '{}-{}-<py>-<abi>-<plat>.whl'".format(
                filename,
                norm_dist,
                norm_ver,
            ),
        )
    if file_dist != norm_dist:
        fail(
            "Invalid wheel filename '{}': distribution component '{}' must be PEP 427 normalized '{}'".format(
                filename,
                file_dist,
                norm_dist,
            ),
        )
    if file_ver != norm_ver:
        fail(
            "Invalid wheel filename '{}': version component '{}' must match '{}'".format(
                filename,
                file_ver,
                norm_ver,
            ),
        )
    if not py_tag or not abi_tag or not plat_tag:
        fail("Invalid wheel filename '{}': empty compatibility tag".format(filename))

def _validate_archive_tree(entries):
    dir_ancestors = {}
    for arcname in sorted(entries.keys()):
        parts = arcname.split("/")
        for i in range(1, len(parts)):
            anc = "/".join(parts[:i])
            if anc not in dir_ancestors:
                dir_ancestors[anc] = arcname
    for arcname in sorted(entries.keys()):
        if arcname in dir_ancestors:
            child = dir_ancestors[arcname]
            fail(
                "Wheel archive path collision: regular file '{}' (from '{}') is a directory ancestor of '{}' (from '{}')".format(
                    arcname,
                    entries[arcname],
                    child,
                    entries[child],
                ),
            )

def _normalize_arcname(raw_path):
    cleaned = raw_path.replace("\\", "/")
    if not cleaned or cleaned.startswith("/") or cleaned.endswith("/"):
        fail("Invalid wheel archive path '{}' (must be a relative file path)".format(raw_path))
    parts = []
    for seg in cleaned.split("/"):
        if seg == "" or seg == ".":
            continue
        if seg == "..":
            if not parts:
                fail("Invalid wheel archive path '{}' (escapes wheel root)".format(raw_path))
            parts.pop()
        else:
            parts.append(seg)
    if not parts:
        fail("Invalid wheel archive path '{}'".format(raw_path))
    return "/".join(parts)

def _rewind_py_wheel_impl(ctx):
    out = ctx.outputs.out
    norm_dist = _normalize_distribution_name(ctx.attr.distribution)
    norm_ver = _normalize_wheel_version(ctx.attr.version)
    _validate_wheel_filename(out.basename, norm_dist, norm_ver)

    args = ctx.actions.args()
    args.add("--output", out.path)
    args.add("--name", ctx.attr.distribution)
    args.add("--version", ctx.attr.version)
    args.add("--summary", ctx.attr.summary)
    args.add("--requires-python", ctx.attr.requires_python)
    if ctx.attr.entry_points:
        args.add("--entry-points", ctx.attr.entry_points)
    for dep in ctx.attr.requires_dist:
        args.add("--requires-dist", dep)
    for extra in sorted(ctx.attr.optional_dependencies.keys()):
        args.add("--provides-extra", extra)
        for dep in ctx.attr.optional_dependencies[extra]:
            args.add("--extra-requires-dist", "{}={}".format(extra, dep))

    prefix = ctx.attr.strip_prefix
    if prefix and not prefix.endswith("/"):
        prefix = prefix + "/"

    dist_info = "{}-{}.dist-info".format(norm_dist, norm_ver)
    reserved_dist_info = {
        dist_info + "/METADATA": True,
        dist_info + "/WHEEL": True,
        dist_info + "/RECORD": True,
    }
    if ctx.attr.entry_points:
        reserved_dist_info[dist_info + "/entry_points.txt"] = True

    inputs = []
    seen_arcnames = {}
    all_entries = {}
    for f in ctx.files.srcs:
        inputs.append(f)
        rel = f.short_path
        if prefix and rel.startswith(prefix):
            rel = rel[len(prefix):]
        norm_rel = _normalize_arcname(rel)
        if norm_rel in reserved_dist_info:
            fail(
                "Duplicate wheel archive path '{}': collides between '{}' and generated wheel metadata '{}'".format(
                    norm_rel,
                    f.short_path,
                    norm_rel,
                ),
            )
        if norm_rel in seen_arcnames:
            fail(
                "Duplicate wheel archive path '{}': provided by '{}' and '{}'".format(
                    norm_rel,
                    seen_arcnames[norm_rel],
                    f.short_path,
                ),
            )
        seen_arcnames[norm_rel] = f.short_path
        all_entries[norm_rel] = f.short_path
        args.add("--file")
        args.add(norm_rel)
        args.add(f.path)

    for meta_path in reserved_dist_info:
        all_entries[meta_path] = "generated:" + meta_path
    _validate_archive_tree(all_entries)

    ctx.actions.run(
        outputs = [out],
        inputs = inputs,
        executable = ctx.executable._builder,
        arguments = [args],
        mnemonic = "PyWheel",
        progress_message = "Building Python wheel %s" % out.short_path,
    )
    return [DefaultInfo(files = depset([out]))]

rewind_py_wheel = rule(
    implementation = _rewind_py_wheel_impl,
    attrs = {
        "out": attr.output(mandatory = True),
        "distribution": attr.string(mandatory = True),
        "version": attr.string(mandatory = True),
        "summary": attr.string(mandatory = True),
        "requires_python": attr.string(default = ">=3.10"),
        "requires_dist": attr.string_list(default = []),
        "optional_dependencies": attr.string_list_dict(default = {}),
        "entry_points": attr.string(default = ""),
        "strip_prefix": attr.string(default = ""),
        "srcs": attr.label_list(allow_files = True, mandatory = True),
        "_builder": attr.label(
            default = Label("//bazel/python:wheel_builder"),
            executable = True,
            cfg = "exec",
        ),
    },
)
