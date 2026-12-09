"""Register hermetic Rust toolchains for macOS and static-musl/glibc Linux targets."""

# buildifier: disable=bzl-visibility
load("@rules_rust//rust/private:repositories.bzl", "rust_register_toolchains")

_HOST_TOOLCHAIN_TRIPLES = {
    "x86_64-apple-darwin": "rust_darwin_amd64",
    "aarch64-apple-darwin": "rust_darwin_arm64",
    "x86_64-unknown-linux-gnu": "rust_linux_amd64",
    "aarch64-unknown-linux-gnu": "rust_linux_arm64",
}

# The musl toolchains require @llvm//constraints/libc:musl so they never match
# glibc platforms. The glibc toolchains leave libc unconstrained so they also
# serve @platforms//host on Linux (exec-configuration builds like proc-macros).
# Registration order in MODULE.bazel makes musl win for musl platforms.
_CROSS_TARGETS = {
    "aarch64-apple-darwin": ["@platforms//os:macos", "@platforms//cpu:aarch64"],
    "x86_64-apple-darwin": ["@platforms//os:macos", "@platforms//cpu:x86_64"],
    "aarch64-unknown-linux-gnu": ["@platforms//os:linux", "@platforms//cpu:aarch64"],
    "aarch64-unknown-linux-musl": ["@platforms//os:linux", "@platforms//cpu:aarch64", "@llvm//constraints/libc:musl"],
    "x86_64-unknown-linux-gnu": ["@platforms//os:linux", "@platforms//cpu:x86_64"],
    "x86_64-unknown-linux-musl": ["@platforms//os:linux", "@platforms//cpu:x86_64", "@llvm//constraints/libc:musl"],
}

def _rust_toolchains_impl(module_ctx):
    rust_register_toolchains(
        hub_name = "rust_toolchains",
        edition = "2021",
        versions = ["1.100.0"],
        toolchain_triples = _HOST_TOOLCHAIN_TRIPLES,
        extra_target_triples = _CROSS_TARGETS,
        rustfmt_toolchain_triples = _HOST_TOOLCHAIN_TRIPLES,
    )
    return module_ctx.extension_metadata(reproducible = True)

rust_toolchains = module_extension(
    implementation = _rust_toolchains_impl,
)
