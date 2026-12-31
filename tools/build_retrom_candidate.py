"""Build the unified CrySirror Web ABI candidate (QLIE + N2System) and deterministic source archive."""
from __future__ import annotations

import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import urllib.request

from retrom_licenses import DEFAULT_PACKAGES, dependency_graph, write_notices

ROOT = Path(__file__).resolve().parents[1]
# Pinned static Regular-weight Noto Sans CJK SC (usWeightClass=400, non-variable).
FONT_COMMIT = "f8d157532fbfaeda587e826d4cd5b21a49186f7c"
FONT_SHA = "2c76254f6fc379fddfce0a7e84fb5385bb135d3e399294f6eeb6680d0365b74b"
FONT_LICENSE_SHA = "6a73f9541c2de74158c0e7cf6b0a58ef774f5a780bf191f2d7ec9cc53efe2bf2"
EXPECTED_WASM_BINDGEN = "wasm-bindgen 0.2.129"
MAX_QLIE_WASM_BYTES = 15 * 1024 * 1024
MAX_N2SYSTEM_WASM_BYTES = 18 * 1024 * 1024
MAX_SOURCE_ARCHIVE_BYTES = 128 * 1024 * 1024

WASM_TARGETS = (
    ("crysirror-qlie-web", "crysirror_qlie_web", "pkg-qlie", "qlie_bg.wasm", MAX_QLIE_WASM_BYTES),
    (
        "crysirror-n2system-web",
        "crysirror_n2system_web",
        "pkg-n2system",
        "n2system_bg.wasm",
        MAX_N2SYSTEM_WASM_BYTES,
    ),
)

JS_BUNDLES = (
    (
        "qlie-bridge.mjs",
        "qlie.mjs",
        "/*! CrySirror QLIE Web Core: MPL-2.0; see LICENSE, THIRD-PARTY-NOTICES.md and crysirror-source.tar.gz. */",
    ),
    (
        "qlie-worker.mjs",
        "qlie-worker.mjs",
        "/*! CrySirror QLIE Web Core: MPL-2.0; see LICENSE, THIRD-PARTY-NOTICES.md and crysirror-source.tar.gz. */",
    ),
    (
        "n2system-bridge.mjs",
        "n2system.mjs",
        "/*! CrySirror N2System Web Core: MPL-2.0; see LICENSE, THIRD-PARTY-NOTICES.md and crysirror-source.tar.gz. */",
    ),
    (
        "n2system-worker.mjs",
        "n2system-worker.mjs",
        "/*! CrySirror N2System Web Core: MPL-2.0; see LICENSE, THIRD-PARTY-NOTICES.md and crysirror-source.tar.gz. */",
    ),
)


def find_workspace_root() -> Path | None:
    for parent in ROOT.parents:
        if (parent / "tools" / "wasm-bindgen").is_dir():
            return parent
    for parent in ROOT.parents:
        if (parent / "project" / "retrom-runtime").is_dir():
            return parent
    return None


def build_env() -> dict[str, str]:
    env = dict(os.environ)
    ws = find_workspace_root()
    if ws is not None:
        node_bin = ws / "project/retrom/.cache/tools/node-v24.22.1-linux-x64/bin"
        if node_bin.is_dir():
            env["PATH"] = f"{node_bin}:{env.get('PATH', '')}"
    cargo_home = Path(env.get("CARGO_HOME", str(Path.home() / ".cargo"))).resolve()
    remap = f"--remap-path-prefix={ROOT}=. --remap-path-prefix={cargo_home}=/cargo"
    env.pop("RUSTFLAGS", None)
    env.pop("CARGO_ENCODED_RUSTFLAGS", None)
    # Match native 8 MiB stack depth on wasm32 so deep VM + video decoder frames never overflow the default 1 MiB stack.
    env["CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS"] = (
        f"{remap} -C link-arg=-zstack-size=8388608"
    )
    return env


def find_wasm_bindgen() -> str:
    if os.environ.get("WASM_BINDGEN"):
        return os.environ["WASM_BINDGEN"]
    ws = find_workspace_root()
    if ws is not None:
        candidate = (
            ws
            / "tools/wasm-bindgen/0.2.129-linux-x64/wasm-bindgen-0.2.129-x86_64-unknown-linux-musl/wasm-bindgen"
        )
        if candidate.is_file():
            return str(candidate)
    return "wasm-bindgen"


def find_wasm_opt() -> str:
    if os.environ.get("WASM_OPT"):
        return os.environ["WASM_OPT"]
    ws = find_workspace_root()
    if ws is not None:
        candidate = ws / "tools/emsdk-7.0.2-linux-x64/upstream/bin/wasm-opt"
        if candidate.is_file():
            return str(candidate)
    found = shutil.which("wasm-opt")
    if found:
        return found
    raise FileNotFoundError("CRYSIRROR_WASM_OPT_NOT_FOUND")


def find_esbuild() -> str:
    if os.environ.get("ESBUILD"):
        return os.environ["ESBUILD"]
    local = ROOT / "platform/retrom/node_modules/.bin/esbuild"
    if local.is_file():
        return str(local)
    ws = find_workspace_root()
    if ws is not None:
        for rel in [
            "project/retrom-runtime/node_modules/.bin/esbuild",
            "project/retrom-core/CrySirror/platform/retrom/node_modules/.bin/esbuild",
            "project/retrom-core/livenyan/platform/retrom/node_modules/.bin/esbuild",
            "project/retrom-core/ethornell-rs/platform/retrom/node_modules/.bin/esbuild",
        ]:
            cand = ws / rel
            if cand.is_file():
                return str(cand)
    found = shutil.which("esbuild")
    if found:
        return found
    raise FileNotFoundError("CRYSIRROR_ESBUILD_NOT_FOUND")


def run(*args, env=None, **kwargs):
    return subprocess.run(args, cwd=ROOT, env=env, check=True, **kwargs)


def git(*args):
    if not (ROOT / ".git").exists():
        identity = json.loads((ROOT / ".retrom-source.json").read_text(encoding="utf-8"))
        dirty = identity["dirty"] or source_rows() != identity["rows"]
        return {
            ("branch", "--show-current"): identity["branch"],
            ("rev-parse", "HEAD"): identity["commit"],
            ("status", "--porcelain"): "modified source snapshot" if dirty else "",
        }[args]
    return subprocess.check_output(["git", *args], cwd=ROOT).decode().strip()


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def sources():
    if not (ROOT / ".git").exists():
        return json.loads((ROOT / ".retrom-source.json").read_text(encoding="utf-8"))["files"]
    return sorted(
        set(git("ls-files", "--cached", "--others", "--exclude-standard", "-z").split("\0")) - {""}
    )


def source_rows(selected_files: list[str] | None = None):
    if not (ROOT / ".git").exists():
        rows = {
            r["path"]: r
            for r in json.loads((ROOT / ".retrom-source.json").read_text(encoding="utf-8"))["rows"]
        }
        names = selected_files if selected_files is not None else sources()
    else:
        rows = {}
        names = selected_files if selected_files is not None else sources()
    for name in names:
        path = ROOT / name
        if path.is_file():
            rows[name] = {
                "path": name,
                "mode": "100755" if path.stat().st_mode & 0o111 else "100644",
                "sha256": digest(path),
            }
        else:
            rows.pop(name, None)
    return [rows[name] for name in sorted(rows)]


def tree_digest(selected_files: list[str] | None = None) -> str:
    return hashlib.sha256(
        json.dumps(
            source_rows(selected_files),
            sort_keys=True,
            separators=(",", ":"),
            ensure_ascii=False,
        ).encode()
    ).hexdigest()


def fetch_verified(url: str, path: Path, expected: str, local_fallbacks: list[Path] | None = None):
    path.parent.mkdir(parents=True, exist_ok=True)
    if not path.exists() or digest(path) != expected:
        for fallback in local_fallbacks or []:
            if fallback.is_file() and digest(fallback) == expected:
                shutil.copyfile(fallback, path)
                break
    if not path.exists() or digest(path) != expected:
        with urllib.request.urlopen(url, timeout=60) as response:
            path.write_bytes(response.read())
    if digest(path) != expected:
        raise ValueError("CRYSIRROR_BUILD_INPUT_HASH_MISMATCH:" + path.name)


def selected_workspace_dirs(packages) -> set[str]:
    dirs = set()
    for pkg in packages:
        if pkg["source"] is not None:
            continue
        folder = Path(pkg["manifest_path"]).parent
        if folder.is_relative_to(ROOT):
            rel = folder.relative_to(ROOT).as_posix()
            if rel and rel != ".":
                dirs.add(rel + "/")
    return dirs


def build_input(name: str, closure_dirs: set[str]) -> bool:
    if name.startswith(("target/", "build/", "dist/", "platform/retrom/node_modules/")):
        return False
    if name in {
        "Cargo.toml",
        "Cargo.lock",
        "LICENSE",
        "retrom-fork.json",
        "RETROM.md",
        "RETROM-NOTICES.md",
        "README.md",
    }:
        return True
    if name.startswith(("platform/retrom/", "tools/", ".github/rpg-runtime/", "vendor/")):
        return True
    if any(name.startswith(prefix) for prefix in closure_dirs):
        if "/tests/fixtures/" in name:
            return False
        return True
    # Keep Cargo.toml + minimal target files for non-closure workspace members so the
    # workspace manifest parses cleanly during offline rebuilds from the source archive.
    if name.startswith("crates/"):
        parts = name.split("/")
        if len(parts) == 3 and parts[2] in ("Cargo.toml", "build.rs"):
            return True
        if len(parts) == 4 and parts[2] == "src" and parts[3] in ("lib.rs", "main.rs"):
            return True
    return False


def archive(output: Path, packages, selected_files: list[str], rows: list[dict]):
    identity = {
        "files": selected_files,
        "rows": rows,
        "branch": git("branch", "--show-current"),
        "commit": git("rev-parse", "HEAD"),
        "dirty": bool(git("status", "--porcelain")),
    }
    entries: dict[str, tuple[Path | None, bytes | None]] = {
        name: (ROOT / name, None) for name in selected_files
    }
    entries[".retrom-source.json"] = (
        None,
        (json.dumps(identity, sort_keys=True, indent=2) + "\n").encode("utf-8"),
    )
    for package in packages:
        if package["source"] is None:
            continue
        folder = Path(package["manifest_path"]).parent
        for path in sorted(folder.rglob("*")):
            if path.is_file() and not path.is_symlink():
                rel = path.relative_to(folder).as_posix()
                if any(
                    part in (".git", "target", "node_modules")
                    for part in path.relative_to(folder).parts
                ):
                    continue
                name = (
                    "dependency-sources/"
                    + package["name"]
                    + "-"
                    + package["version"]
                    + "/"
                    + rel
                )
                entries[name] = (path, None)
    with (
        output.open("wb") as file,
        gzip.GzipFile(filename="", mode="wb", fileobj=file, mtime=0) as compressed,
        tarfile.open(fileobj=compressed, mode="w|") as tar,
    ):
        for name, (path, content) in sorted(entries.items()):
            raw = content if content is not None else path.read_bytes()
            entry = tarfile.TarInfo("crysirror/" + name)
            entry.size = len(raw)
            entry.mode = 0o755 if path and path.stat().st_mode & 0o111 else 0o644
            tar.addfile(entry, io.BytesIO(raw))
    if output.stat().st_size > MAX_SOURCE_ARCHIVE_BYTES:
        raise ValueError(
            f"CRYSIRROR_SOURCE_ARCHIVE_TOO_LARGE: {output.stat().st_size} > {MAX_SOURCE_ARCHIVE_BYTES}"
        )


def main():
    output = Path(sys.argv[1])
    if (
        not output.is_absolute()
        or output.is_symlink()
        or (output.exists() and any(output.iterdir()))
    ):
        raise ValueError("CRYSIRROR_EMPTY_ABSOLUTE_OUTPUT_REQUIRED")
    output.mkdir(parents=True, exist_ok=True)
    env = build_env()

    run(
        "cargo",
        "test",
        "--locked",
        "-p",
        "crysirror-retrom-web",
        "-p",
        "crysirror-qlie-web",
        "-p",
        "crysirror-n2system-web",
        "--lib",
        env=env,
    )

    packages = dependency_graph(packages=DEFAULT_PACKAGES, env=env)
    closure_dirs = selected_workspace_dirs(packages)
    selected_files = [
        name for name in sources() if build_input(name, closure_dirs) and (ROOT / name).is_file()
    ]
    rows_before = source_rows(selected_files)
    source_sha = hashlib.sha256(
        json.dumps(rows_before, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()
    ).hexdigest()

    ws = find_workspace_root()
    font_fallbacks = []
    license_fallbacks = []
    if ws is not None:
        for core_dir in ("CrySirror", "ethornell-rs", "livenyan"):
            font_fallbacks.append(
                ws / f"project/retrom-core/{core_dir}/dist/retrom-inputs/font/NotoSansSC.ttf"
            )
            license_fallbacks.append(
                ws / f"project/retrom-core/{core_dir}/dist/retrom-inputs/font/OFL.txt"
            )

    font_root = ROOT / "dist/retrom-inputs/font"
    font = font_root / "NotoSansSC.ttf"
    font_license = font_root / "OFL.txt"
    fetch_verified(
        f"https://raw.githubusercontent.com/notofonts/noto-cjk/{FONT_COMMIT}/Sans/OTF/SimplifiedChinese/NotoSansCJKsc-Regular.otf",
        font,
        FONT_SHA,
        font_fallbacks,
    )
    fetch_verified(
        f"https://raw.githubusercontent.com/notofonts/noto-cjk/{FONT_COMMIT}/Sans/LICENSE",
        font_license,
        FONT_LICENSE_SHA,
        license_fallbacks,
    )

    jobs = os.environ.get("CRYSIRROR_BUILD_JOBS") or os.environ.get("QLIE_BUILD_JOBS", "6")
    # Build each web target in its own Cargo invocation so workspace feature
    # unification never leaks one engine's optional codecs/formats (e.g.
    # n2system's video-mpeg/video-wmv/tga/dds/mp3) into another target's WASM.
    for crate_name, _, _, _, _ in WASM_TARGETS:
        run(
            "cargo",
            "build",
            "--locked",
            "--profile",
            "wasm-release",
            "--target",
            "wasm32-unknown-unknown",
            "-j",
            jobs,
            "-p",
            crate_name,
            env=env,
        )

    bindgen = find_wasm_bindgen()
    bindgen_version = subprocess.check_output([bindgen, "--version"], env=env).decode().strip()
    if bindgen_version != EXPECTED_WASM_BINDGEN:
        raise ValueError(f"CRYSIRROR_WASM_BINDGEN_VERSION_MISMATCH: {bindgen_version}")

    wasm_opt = find_wasm_opt()
    opt_level = os.environ.get("CRYSIRROR_WASM_OPT_LEVEL") or os.environ.get(
        "QLIE_WASM_OPT_LEVEL", "-Oz"
    )

    for _, lib_name, pkg_subdir, out_wasm_name, max_bytes in WASM_TARGETS:
        pkg_dir = ROOT / "build/retrom" / pkg_subdir
        pkg_dir.mkdir(parents=True, exist_ok=True)
        run(
            bindgen,
            str(ROOT / f"target/wasm32-unknown-unknown/wasm-release/{lib_name}.wasm"),
            "--target",
            "web",
            "--out-dir",
            str(pkg_dir),
            env=env,
        )
        wasm_out = output / out_wasm_name
        run(
            wasm_opt,
            opt_level,
            "--enable-bulk-memory",
            "--enable-nontrapping-float-to-int",
            "--enable-sign-ext",
            "--enable-mutable-globals",
            str(pkg_dir / f"{lib_name}_bg.wasm"),
            "-o",
            str(wasm_out),
            env=env,
        )
        wasm_size = wasm_out.stat().st_size
        if wasm_size > max_bytes:
            raise ValueError(
                f"CRYSIRROR_WASM_TOO_LARGE({out_wasm_name}): {wasm_size} bytes > {max_bytes} bytes"
            )

    run("npm", "test", "--prefix", "platform/retrom", env=env)

    esbuild = find_esbuild()
    for entry, name, banner in JS_BUNDLES:
        run(
            esbuild,
            "platform/retrom/" + entry,
            "--bundle",
            "--format=esm",
            "--target=es2022",
            "--legal-comments=inline",
            "--minify",
            f"--banner:js={banner}",
            f"--outfile={output / name}",
            env=env,
        )

    shutil.copyfile(ROOT / "platform/retrom/audio-worklet.mjs", output / "audio-worklet.mjs")
    shutil.copyfile(font, output / "font.ttf")
    shutil.copyfile(font_license, output / "FONT-OFL.txt")
    shutil.copyfile(ROOT / "LICENSE", output / "LICENSE")

    write_notices(output / "THIRD-PARTY-NOTICES.md", packages)
    archive(output / "crysirror-source.tar.gz", packages, selected_files, rows_before)

    if tree_digest(selected_files) != source_sha:
        raise ValueError("CRYSIRROR_SOURCE_CHANGED_DURING_BUILD")

    descriptor = {
        "schemaVersion": 1,
        "kind": "RETROM_CORE_CANDIDATE_V1",
        "coreId": "crysirror",
        "repository": "https://github.com/retrom-project/CrySirror",
        "branch": git("branch", "--show-current"),
        "commit": git("rev-parse", "HEAD"),
        "dirty": bool(git("status", "--porcelain")),
        "sourceTreeSha256": source_sha,
        "adapterAbi": "crysirror-host-v1",
        "files": [
            {"filename": p.name, "sizeBytes": p.stat().st_size, "sha256": digest(p)}
            for p in sorted(output.iterdir())
        ],
    }
    (output / "retrom-core-candidate.json").write_text(
        json.dumps(descriptor, sort_keys=True, indent=2) + "\n", encoding="utf-8"
    )


if __name__ == "__main__":
    main()
