"""Starlark transition and wrapper rule for building Linux glibc DSOs."""

_MUSL_TO_GLIBC_PLATFORM = {
    "//bazel/platforms:linux_x86_64": "//bazel/platforms:linux_x86_64_glibc",
    "//bazel/platforms:linux_arm64": "//bazel/platforms:linux_arm64_glibc",
    "//bazel/platforms:linux_x86_64_gnu": "//bazel/platforms:linux_x86_64_glibc",
    "//bazel/platforms:linux_arm64_gnu": "//bazel/platforms:linux_arm64_glibc",
    "//bazel/platforms:linux_host": "//bazel/platforms:linux_host_glibc",
}

def _normalize_label_str(label):
    s = str(label)
    if s.startswith("@@"):
        return s[2:]
    if s.startswith("@"):
        return s[1:]
    return s

def _glibc_dso_transition_impl(settings, _attr):
    platforms = settings["//command_line_option:platforms"]
    if not platforms:
        return {"//command_line_option:platforms": platforms}

    if type(platforms) == "list":
        changed = False
        updated = []
        for p in platforms:
            mapped = _MUSL_TO_GLIBC_PLATFORM.get(_normalize_label_str(p))
            if mapped:
                updated.append(mapped)
                changed = True
            else:
                updated.append(p)
        if not changed:
            return {"//command_line_option:platforms": platforms}
        return {"//command_line_option:platforms": updated}

    mapped = _MUSL_TO_GLIBC_PLATFORM.get(_normalize_label_str(platforms))
    if mapped:
        return {"//command_line_option:platforms": mapped}
    return {"//command_line_option:platforms": platforms}

glibc_dso_transition = transition(
    implementation = _glibc_dso_transition_impl,
    inputs = ["//command_line_option:platforms"],
    outputs = ["//command_line_option:platforms"],
)

def _glibc_dso_impl(ctx):
    src_target = ctx.attr.src[0] if type(ctx.attr.src) == "list" else ctx.attr.src
    src_info = src_target[DefaultInfo]
    if ctx.attr.out:
        src_files = src_info.files.to_list()
        if len(src_files) != 1:
            fail("glibc_dso(out = ...) requires src to produce exactly 1 file, got {}".format(len(src_files)))
        out_file = ctx.actions.declare_file(ctx.attr.out)
        ctx.actions.symlink(output = out_file, target_file = src_files[0])
        return [
            DefaultInfo(
                files = depset([out_file]),
                runfiles = src_info.default_runfiles,
            ),
        ]
    return [
        DefaultInfo(
            files = src_info.files,
            runfiles = src_info.default_runfiles,
        ),
    ]

glibc_dso = rule(
    implementation = _glibc_dso_impl,
    attrs = {
        "src": attr.label(
            mandatory = True,
            cfg = glibc_dso_transition,
        ),
        "out": attr.string(default = ""),
    },
)
