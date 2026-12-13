"""Bzlmod module extension exposing prebuilt rewindjvm/rewindpy tools and runtimes."""

def _resolve_artifact(rctx, explicit, candidates, which_name):
    repo_root = rctx.attr.repo_root
    searched = []

    if explicit:
        explicit_path = rctx.path(explicit) if explicit.startswith("/") else rctx.path(repo_root + "/" + explicit)
        if explicit_path.exists:
            return explicit_path
        searched.append(str(explicit_path))

    for rel in candidates:
        cand = rctx.path(repo_root + "/" + rel)
        if cand.exists:
            return cand
        searched.append(str(cand))

    if which_name:
        on_path = rctx.which(which_name)
        if on_path != None and on_path.exists:
            return on_path
        searched.append("PATH:" + which_name)

    fail(
        ("Missing rewind artifact (searched: {}). Build the artifact or configure " +
         "rewind.toolchain(rewindjvm_path = ..., rewindpy_path = ..., agent_jar_path = ..., py_pkg_dir = ...) in MODULE.bazel.").format(
            ", ".join(searched),
        ),
    )

def _rewind_toolchain_repo_impl(rctx):
    repo_root = rctx.attr.repo_root
    if not repo_root:
        fail("rewind_toolchain_repo requires repo_root")

    rewindjvm_src = _resolve_artifact(
        rctx,
        rctx.attr.rewindjvm_path,
        [
            "bazel-bin/crates/rewind-cli/rewind",
            "bazel-bin/crates/rewind-cli/rewindjvm",
            "target/release/rewindjvm",
            "target/release/rewind",
            "target/debug/rewindjvm",
            "target/debug/rewind",
        ],
        "rewindjvm",
    )
    rewindpy_src = _resolve_artifact(
        rctx,
        rctx.attr.rewindpy_path,
        [
            "bazel-bin/crates/rewind-cli/rewindpy",
            "bazel-bin/crates/rewind-cli/rewind",
            "target/release/rewindpy",
            "target/debug/rewindpy",
        ],
        "rewindpy",
    )
    agent_jar_src = _resolve_artifact(
        rctx,
        rctx.attr.agent_jar_path,
        [
            "bazel-bin/java/rewind-agent/build/libs/rewind-agent-all.jar",
            "java/rewind-agent/build/libs/rewind-agent-all.jar",
        ],
        "",
    )
    py_pkg_dir = _resolve_artifact(
        rctx,
        rctx.attr.py_pkg_dir,
        ["python/src/rewindpy"],
        "",
    )

    for label, src_path in [
        ("rewindjvm", rewindjvm_src),
        ("rewindpy", rewindpy_src),
        ("rewind-agent-all.jar", agent_jar_src),
    ]:
        rctx.symlink(src_path, label)

    queue = [(py_pkg_dir, "")]
    for _ in range(32):
        if not queue:
            break
        next_queue = []
        for dir_path, rel_prefix in queue:
            for entry in dir_path.readdir():
                name = entry.basename
                if name in ("__pycache__", ".pytest_cache"):
                    continue
                if name.endswith(".pyc") or name.endswith(".pyo"):
                    continue
                rel = name if not rel_prefix else rel_prefix + "/" + name
                if entry.is_dir:
                    next_queue.append((entry, rel))
                else:
                    rctx.symlink(entry, "python/rewindpy/" + rel)
        queue = next_queue
    if queue:
        fail("rewindpy package directory exceeds max traversal depth under '{}'".format(py_pkg_dir))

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
    srcs = glob(
        ["python/rewindpy/**"],
        exclude = ["**/__pycache__/**", "**/.pytest_cache/**", "**/*.pyc", "**/*.pyo"],
    ),
)

py_library(
    name = "rewindpy_lib",
    srcs = glob(["python/rewindpy/**/*.py"]),
    data = glob(
        ["python/rewindpy/**"],
        exclude = ["python/rewindpy/**/*.py", "**/__pycache__/**", "**/.pytest_cache/**", "**/*.pyc", "**/*.pyo"],
        allow_empty = True,
    ),
    imports = ["python"],
)
""",
    )

rewind_toolchain_repo = repository_rule(
    implementation = _rewind_toolchain_repo_impl,
    attrs = {
        "repo_root": attr.string(mandatory = True),
        "rewindjvm_path": attr.string(default = ""),
        "rewindpy_path": attr.string(default = ""),
        "agent_jar_path": attr.string(default = ""),
        "py_pkg_dir": attr.string(default = ""),
    },
    local = True,
)

_toolchain_tag = tag_class(
    attrs = {
        "repo_root": attr.string(default = ""),
        "rewindjvm_path": attr.string(default = ""),
        "rewindpy_path": attr.string(default = ""),
        "agent_jar_path": attr.string(default = ""),
        "py_pkg_dir": attr.string(default = ""),
    },
)

def _rewind_extension_impl(module_ctx):
    configured_root = ""
    rewindjvm_path = ""
    rewindpy_path = ""
    agent_jar_path = ""
    py_pkg_dir = ""
    for mod in module_ctx.modules:
        for tag in mod.tags.toolchain:
            if tag.repo_root:
                configured_root = tag.repo_root
            if tag.rewindjvm_path:
                rewindjvm_path = tag.rewindjvm_path
            if tag.rewindpy_path:
                rewindpy_path = tag.rewindpy_path
            if tag.agent_jar_path:
                agent_jar_path = tag.agent_jar_path
            if tag.py_pkg_dir:
                py_pkg_dir = tag.py_pkg_dir

    if not configured_root:
        # <repo_root>/bazel/rules_rewind/MODULE.bazel -> walk up 3 dirs
        module_file = module_ctx.path(Label("@rules_rewind//:MODULE.bazel")).realpath
        configured_root = str(module_file.dirname.dirname.dirname)

    rewind_toolchain_repo(
        name = "rewind_tools",
        repo_root = configured_root,
        rewindjvm_path = rewindjvm_path,
        rewindpy_path = rewindpy_path,
        agent_jar_path = agent_jar_path,
        py_pkg_dir = py_pkg_dir,
    )

rewind = module_extension(
    implementation = _rewind_extension_impl,
    tag_classes = {
        "toolchain": _toolchain_tag,
    },
)
