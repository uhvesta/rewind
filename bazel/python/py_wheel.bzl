"""Deterministic pure-Python wheel Starlark rule."""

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

    dist_info = "{}-{}.dist-info".format(ctx.attr.distribution, ctx.attr.version)
    reserved_dist_info = {
        dist_info + "/METADATA": True,
        dist_info + "/WHEEL": True,
        dist_info + "/RECORD": True,
    }
    if ctx.attr.entry_points:
        reserved_dist_info[dist_info + "/entry_points.txt"] = True

    inputs = []
    seen_arcnames = {}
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
        args.add("--file")
        args.add(norm_rel)
        args.add(f.path)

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
