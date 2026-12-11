"""Starlark macro for running pytest suites under Bazel's hermetic rules_python toolchain."""

load("@rules_python//python:defs.bzl", "py_test")

def pytest_test(
        name,
        srcs,
        deps = [],
        data = [],
        args = [],
        env = {},
        imports = [],
        chdir = None,
        size = "medium",
        timeout = None,
        tags = [],
        **kwargs):
    """Runs pytest against `srcs` using Bazel's hermetic Python + pytest."""
    chdir_args = ["--chdir", chdir] if chdir else []
    py_test(
        name = name,
        main = "//bazel/python:pytest_runner.py",
        srcs = ["//bazel/python:pytest_runner.py"] + srcs,
        args = chdir_args + ["-v", "--tb=short"] + args + ["$(location %s)" % s for s in srcs],
        deps = deps + ["@pip//pytest"],
        data = data,
        env = env,
        imports = imports,
        size = size,
        timeout = timeout,
        tags = tags,
        **kwargs
    )
