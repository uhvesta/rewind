"""Bzlmod module extension exposing prebuilt rewindjvm/rewindpy tools and runtimes."""

def _rewind_toolchain_repo_impl(rctx):
    repo_root = rctx.attr.repo_root
    if not repo_root:
        fail("rewind_toolchain_repo requires repo_root")

    rewindjvm_src = rctx.path(repo_root + "/target/release/rewindjvm")
    rewindpy_src = rctx.path(repo_root + "/target/release/rewindpy")
    agent_jar_src = rctx.path(repo_root + "/java/rewind-agent/build/libs/rewind-agent-all.jar")
    py_pkg_dir = rctx.path(repo_root + "/python/src/rewindpy")

    for label, src_path in [
        ("rewindjvm", rewindjvm_src),
        ("rewindpy", rewindpy_src),
        ("rewind-agent-all.jar", agent_jar_src),
    ]:
        if not src_path.exists:
            fail(
                "Missing built rewind artifact at '{}'. Run scripts/build_all.sh first.".format(
                    src_path,
                ),
            )
        rctx.symlink(src_path, label)

    if not py_pkg_dir.exists:
        fail("Missing rewindpy Python package directory at '{}'".format(py_pkg_dir))

    for entry in py_pkg_dir.readdir():
        name = entry.basename
        if name.endswith(".py"):
            rctx.symlink(entry, "python/rewindpy/" + name)

    rctx.file(
        "BUILD.bazel",
        """load("@rules_python//python:defs.bzl", "py_library")

package(default_visibility = ["//visibility:public"])

exports_files([
    "rewindjvm",
    "rewindpy",
    "rewind-agent-all.jar",
])

filegroup(
    name = "rewindjvm_bin",
    srcs = ["rewindjvm"],
)

filegroup(
    name = "rewindpy_bin",
    srcs = ["rewindpy"],
)

filegroup(
    name = "agent_jar",
    srcs = ["rewind-agent-all.jar"],
)

filegroup(
    name = "rewindpy_src",
    srcs = glob(["python/rewindpy/*.py"]),
)

py_library(
    name = "rewindpy_lib",
    srcs = glob(["python/rewindpy/*.py"]),
    imports = ["python"],
)
""",
    )

rewind_toolchain_repo = repository_rule(
    implementation = _rewind_toolchain_repo_impl,
    attrs = {
        "repo_root": attr.string(mandatory = True),
    },
    local = True,
)

_toolchain_tag = tag_class(
    attrs = {
        "repo_root": attr.string(default = ""),
    },
)

def _rewind_extension_impl(module_ctx):
    configured_root = ""
    for mod in module_ctx.modules:
        for tag in mod.tags.toolchain:
            if tag.repo_root:
                configured_root = tag.repo_root

    if not configured_root:
        # <repo_root>/bazel/rules_rewind/MODULE.bazel -> walk up 3 dirs
        module_file = module_ctx.path(Label("@rules_rewind//:MODULE.bazel")).realpath
        configured_root = str(module_file.dirname.dirname.dirname)

    rewind_toolchain_repo(
        name = "rewind_tools",
        repo_root = configured_root,
    )

rewind = module_extension(
    implementation = _rewind_extension_impl,
    tag_classes = {
        "toolchain": _toolchain_tag,
    },
)
