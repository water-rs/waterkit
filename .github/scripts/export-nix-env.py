#!/usr/bin/env python3
"""Export Nix devShell environment variables into $GITHUB_ENV.

Never sets global LD_LIBRARY_PATH, CC, CXX, or AR. Inserts Nix store bin
directories ahead of standard system directories (/usr/bin, /bin, ...) while
preserving ~/.cargo/bin, $RUNNER_TEMP, and toolchain prefixes.
"""

import glob
import json
import os
import shlex
import sys


SYSTEM_BINS = {
    "/usr/local/sbin",
    "/usr/local/bin",
    "/usr/sbin",
    "/usr/bin",
    "/sbin",
    "/bin",
}

FORBIDDEN_EXPORTS = ("LD_LIBRARY_PATH", "CC", "CXX", "AR")


def dedup(items):
    seen = set()
    out = []
    for item in items:
        if item and item not in seen:
            seen.add(item)
            out.append(item)
    return out


def dedup_flag_pairs(tokens):
    seen = set()
    out = []
    i = 0
    while i < len(tokens):
        tok = tokens[i]
        if tok in ("-isystem", "-I", "-L", "-rpath") and i + 1 < len(tokens):
            pair = (tok, tokens[i + 1])
            if pair not in seen:
                seen.add(pair)
                out.extend(pair)
            i += 2
        else:
            if tok not in seen:
                seen.add(tok)
                out.append(tok)
            i += 1
    return out


def exported(variables, name):
    entry = variables.get(name)
    if entry and entry.get("type") == "exported":
        return entry.get("value", "")
    return ""


def main():
    if len(sys.argv) < 4:
        raise SystemExit(
            f"Usage: {sys.argv[0]} <cc|tools> <github_env_path> <dev_env_json>..."
        )

    mode = sys.argv[1]
    if mode not in ("cc", "tools"):
        raise SystemExit(f"Unknown mode '{mode}' (expected: cc, tools)")
    github_env = sys.argv[2]
    json_files = sys.argv[3:]
    uses_cc_wrapper = mode == "cc"

    nix_path_dirs = []
    pkg_config_dirs = []
    cflags_tokens = []
    ldflags_tokens = []
    rpath_tokens = []
    extra_exports = {}
    mesa_lib = None

    for path in json_files:
        with open(path, "r", encoding="utf-8") as fh:
            data = json.load(fh)
        variables = data.get("variables", {})

        for entry in exported(variables, "PATH").split(":"):
            if entry.startswith("/nix/store/"):
                nix_path_dirs.append(entry)

        if uses_cc_wrapper:
            for entry in exported(variables, "PKG_CONFIG_PATH").split(":"):
                if entry:
                    pkg_config_dirs.append(entry)

            cflags = exported(variables, "NIX_CFLAGS_COMPILE")
            if cflags:
                cflags_tokens.extend(shlex.split(cflags))

            ldflags = exported(variables, "NIX_LDFLAGS")
            if ldflags:
                ldflags_tokens.extend(shlex.split(ldflags))

            rpaths = exported(variables, "WATERKIT_NIX_RPATH_LDFLAGS")
            if rpaths:
                rpath_tokens.extend(shlex.split(rpaths))

            for key in (
                "LIBCLANG_PATH",
                "WGPU_BACKEND",
                "GALLIUM_OVERRIDE_CPU_CAPS",
            ):
                val = exported(variables, key)
                if val:
                    extra_exports[key] = val

            mesa_val = exported(variables, "WATERKIT_NIX_MESA_LIB")
            if mesa_val:
                mesa_lib = mesa_val

            for key, entry in variables.items():
                if (
                    entry.get("type") == "exported"
                    and entry.get("value")
                    and key.startswith(
                        (
                            "NIX_CC_WRAPPER_TARGET_HOST_",
                            "NIX_BINTOOLS_WRAPPER_TARGET_HOST_",
                            "NIX_PKG_CONFIG_WRAPPER_TARGET_HOST_",
                        )
                    )
                ):
                    extra_exports[key] = entry["value"]

    nix_path_dirs = dedup(nix_path_dirs)
    pkg_config_dirs = dedup(pkg_config_dirs)

    if uses_cc_wrapper:
        if not mesa_lib:
            raise SystemExit("linux-deps did not export WATERKIT_NIX_MESA_LIB")
        icd_matches = sorted(
            glob.glob(
                os.path.join(mesa_lib, "share", "vulkan", "icd.d", "lvp_icd.*.json")
            )
        )
        if len(icd_matches) != 1:
            raise SystemExit(
                f"Expected exactly one Lavapipe ICD manifest under {mesa_lib}, found: {icd_matches}"
            )
        icd_path = icd_matches[0]
        extra_exports["VK_DRIVER_FILES"] = icd_path
        extra_exports["VK_ICD_FILENAMES"] = icd_path

    current_path = [p for p in os.environ.get("PATH", "").split(":") if p]
    filtered_current = [p for p in current_path if p not in nix_path_dirs]
    insert_at = next(
        (idx for idx, entry in enumerate(filtered_current) if entry in SYSTEM_BINS),
        len(filtered_current),
    )
    new_path = dedup(
        filtered_current[:insert_at] + nix_path_dirs + filtered_current[insert_at:]
    )

    exports = {"PATH": ":".join(new_path)}

    if uses_cc_wrapper:
        existing_pkg_config = [
            p for p in os.environ.get("PKG_CONFIG_PATH", "").split(":") if p
        ]
        merged_pkg_config = dedup(existing_pkg_config + pkg_config_dirs)
        if merged_pkg_config:
            exports["PKG_CONFIG_PATH"] = ":".join(merged_pkg_config)

        existing_cflags = shlex.split(os.environ.get("NIX_CFLAGS_COMPILE", ""))
        merged_cflags = dedup_flag_pairs(existing_cflags + cflags_tokens)
        if merged_cflags:
            exports["NIX_CFLAGS_COMPILE"] = " ".join(merged_cflags)

        existing_ldflags = shlex.split(os.environ.get("NIX_LDFLAGS", ""))
        merged_ldflags = dedup_flag_pairs(
            existing_ldflags + ldflags_tokens + rpath_tokens
        )
        if merged_ldflags:
            exports["NIX_LDFLAGS"] = " ".join(merged_ldflags)

    exports.update(extra_exports)

    for forbidden in FORBIDDEN_EXPORTS:
        if forbidden in exports:
            raise SystemExit(f"Forbidden global env export: {forbidden}")

    with open(github_env, "a", encoding="utf-8") as out:
        for key, value in exports.items():
            if "\n" in value:
                raise SystemExit(f"Unexpected newline in exported variable {key}")
            out.write(f"{key}={value}\n")


if __name__ == "__main__":
    main()
