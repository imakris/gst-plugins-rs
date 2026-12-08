#!/usr/bin/env python3
"""Build and release the selected RTP plugin; application builds do not run this."""

from __future__ import annotations

import argparse
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import tarfile
import tempfile
import urllib.request
import zipfile

ROOT = Path(__file__).resolve().parents[2]
CONFIG = json.loads((Path(__file__).with_name("component.json")).read_text())
NOTICE = re.compile(r"^(?:licen[cs]e|copying|copyright|notice|authors|unlicense)(?:$|[._-])", re.I)


def run(*command, cwd=ROOT, env=None, capture=False):
    return subprocess.run(command, cwd=cwd, env=env, check=True, text=True,
                          stdout=subprocess.PIPE if capture else None).stdout


def digest(path):
    with Path(path).open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def write_json(path, value):
    Path(path).write_text(json.dumps(value, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def source_commit():
    return run("git", "rev-parse", "HEAD", capture=True).strip()


def clean_source():
    if run("git", "status", "--porcelain", "--untracked-files=no", capture=True):
        raise ValueError("Release production requires an unchanged committed source tree")


def release_tag():
    version = CONFIG["version"]
    if not re.fullmatch(r"\d+\.\d+\.\d+-vnm\.\d+", version):
        raise ValueError("Component version must be <upstream-version>-vnm.<revision>")
    return "vnm-rtp-" + version


def asset_url(archive):
    return f"https://github.com/{CONFIG['source_repository']}/releases/download/{release_tag()}/{archive}"


def identity(commit, source):
    fields = ("schema_version", "component", "version", "source_repository",
              "upstream_repository", "upstream_commit", "rust_toolchain")
    return {**{key: CONFIG[key] for key in fields}, "source_commit": commit, "source": source}


def prepare_source(output):
    clean_source()
    output.mkdir(parents=True, exist_ok=True)
    commit = source_commit()
    name = f"gstrsrtp-{CONFIG['version']}-source.tar.gz"
    destination = output / name
    process = subprocess.Popen(["git", "archive", "--format=tar",
                                f"--prefix=gstrsrtp-{CONFIG['version']}-source/", commit],
                               cwd=ROOT, stdout=subprocess.PIPE)
    with destination.open("wb") as stream, gzip.GzipFile(filename="", fileobj=stream, mode="wb", mtime=0) as compressed:
        shutil.copyfileobj(process.stdout, compressed)
    if process.wait():
        raise RuntimeError("git archive failed")
    source = {"archive": name, "url": asset_url(name), "sha256": digest(destination)}
    write_json(output / "source.json", identity(commit, source))
    if path := os.environ.get("GITHUB_OUTPUT"):
        with open(path, "a", encoding="utf-8") as stream:
            stream.write(f"version={CONFIG['version']}\ntag={release_tag()}\nrust_toolchain={CONFIG['rust_toolchain']}\n")


def windows_sdk(destination):
    sdk = CONFIG["windows_sdk"]
    marker = destination / "vnm-sdk-input.json"
    if marker.is_file() and json.loads(marker.read_text()) == sdk:
        return
    if destination.exists():
        raise ValueError(f"SDK destination has no matching receipt: {destination}")
    destination.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=destination.parent) as temporary:
        installer = Path(temporary) / "gstreamer-sdk.exe"
        with urllib.request.urlopen(sdk["url"], timeout=60) as response, installer.open("wb") as output:
            shutil.copyfileobj(response, output)
        if digest(installer) != sdk["sha256"]:
            raise ValueError("GStreamer SDK installer checksum mismatch")
        run(str(installer), "/CURRENTUSER", "/PORTABLE=1", "/TYPE=devel", "/VERYSILENT",
            "/SUPPRESSMSGBOXES", "/NORESTART", f"/DIR={destination}")
    for relative in ("bin/pkg-config.exe", "bin/gst-inspect-1.0.exe",
                     "lib/gstreamer-1.0/gstrsrtp.dll", "share/versions.txt"):
        if not (destination / relative).is_file():
            raise ValueError(f"Incomplete GStreamer SDK: {relative}")
    write_json(marker, sdk)


def build_environment(target, work, sdk):
    environment = dict(os.environ)
    environment.update(CARGO_TARGET_DIR=str(work / "cargo"), CARGO_BUILD_JOBS="4",
                       CARGO_PROFILE_RELEASE_DEBUG="0", CARGO_PROFILE_RELEASE_STRIP="symbols")
    if target == "windows-x86_64":
        if sdk is None:
            raise ValueError("Windows production requires --sdk")
        environment.update(PKG_CONFIG=str(sdk / "bin/pkg-config.exe"),
                           PKG_CONFIG_PATH=str(sdk / "lib/pkgconfig"), PKG_CONFIG_ALLOW_CROSS="1",
                           RUSTFLAGS="-C link-arg=/Brepro")
        environment["PATH"] = str(sdk / "bin") + os.pathsep + environment["PATH"]
    else:
        environment["RUSTFLAGS"] = "-C target-cpu=x86-64-v2"
    return environment


def cargo_build(directory, target, environment):
    # Upstream's version helper embeds git HEAD. Reusing the package across a
    # source-only release commit must not reuse the previous embedded revision.
    run("cargo", "clean", "-p", "gst-plugin-rtp", "--release", "--target", target,
        cwd=directory, env=environment)
    command = ["cargo", "build", "--locked", "--release", "-p", "gst-plugin-rtp",
               "--target", target, "--jobs", "4", "--message-format=json-render-diagnostics"]
    process = subprocess.Popen(command, cwd=directory, env=environment, text=True, stdout=subprocess.PIPE)
    manifests = {}
    for line in process.stdout:
        message = json.loads(line)
        if message.get("reason") == "compiler-artifact":
            manifests[message["manifest_path"]] = message["package_id"]
        elif message.get("reason") == "compiler-message":
            print(message["message"].get("rendered", ""), end="")
    if process.wait():
        raise RuntimeError("RTP plugin compilation failed")
    return manifests


def compile_probe(output, environment, sdk):
    source = Path(__file__).with_name("twcc_feedback.cpp")
    binary = output / ("twcc_feedback.exe" if sdk else "twcc_feedback")
    if sdk:
        includes = [sdk / "include/gstreamer-1.0", sdk / "include/glib-2.0", sdk / "lib/glib-2.0/include"]
        run("cl", "/nologo", "/std:c++20", "/EHsc", "/O2", "/MD", str(source),
            f"/Fe:{binary}", f"/Fo:{output / 'twcc_feedback.obj'}",
            *[f"/I{path}" for path in includes], "/link", f"/LIBPATH:{sdk / 'lib'}",
            "gstreamer-1.0.lib", "gstapp-1.0.lib", "gobject-2.0.lib", "glib-2.0.lib", env=environment)
    else:
        pkg_config = environment.get("PKG_CONFIG", "pkg-config")
        flags = shlex.split(run(pkg_config, "--cflags", "--libs", "gstreamer-1.0", "gstreamer-app-1.0",
                                env=environment, capture=True))
        run("c++", "-std=c++20", "-O2", "-pthread", str(source), "-o", str(binary), *flags, env=environment)
    return binary


def inspect_probe(probe, module, environment):
    text = run(str(probe), str(module), "rtpgccbwe", "--describe", "--discover", env=environment, capture=True)
    values = dict(line.split("=", 1) for line in text.splitlines())
    if Path(values["plugin_path"]).resolve() != module.resolve():
        raise ValueError(f"GStreamer selected an unexpected plugin: {values['plugin_path']}")
    return values


def qualify(target, work, sdk):
    work.mkdir(parents=True, exist_ok=True)
    spec = CONFIG["targets"][target]
    environment = build_environment(target, work, sdk)
    actual_rust = run("rustc", "--version", env=environment, capture=True).split()[1]
    if actual_rust != CONFIG["rust_toolchain"]:
        raise ValueError(f"Expected Rust {CONFIG['rust_toolchain']}, found {actual_rust}")
    module = work / "cargo" / spec["rust_target"] / "release" / spec["module"]
    stock_tree = work / "upstream"
    run("git", "worktree", "add", "--detach", str(stock_tree), CONFIG["upstream_commit"])
    try:
        cargo_build(stock_tree, spec["rust_target"], environment)
        stock = work / "stock" / spec["module"]
        stock.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(module, stock)
    finally:
        run("git", "worktree", "remove", "--force", str(stock_tree))
    manifests = cargo_build(ROOT, spec["rust_target"], environment)
    # GStreamer scans plugin paths recursively. Cargo also emits a same-named
    # cdylib under release/deps; expose only the production artifact to discovery.
    patched = work / "patched" / spec["module"]
    patched.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(module, patched)
    module = patched
    run("cargo", "test", "--locked", "--release", "-p", "gst-plugin-rtp", "--lib",
        "--target", spec["rust_target"], "--jobs", "4", "gcc::", env=environment)
    probe = compile_probe(work, environment, sdk)
    environment["GST_REGISTRY_1_0"] = str(work / "registry.bin")
    environment["GST_PLUGIN_PATH_1_0"] = str(stock.parent)
    inspect_probe(probe, stock, environment)  # Seed a registry with the stock factory.
    with (work / "upstream-synthetic.csv").open("w") as log:
        subprocess.run([str(probe), str(stock), "rtpgccbwe", "--expect-collapsed-budget",
                        "--quiet-ms=0", "--sparse-ms=400"], env=environment, check=True, stdout=log)
    environment["GST_PLUGIN_PATH_1_0"] = str(module.parent)
    description = inspect_probe(probe, module, environment)  # Must override that existing registry entry.
    short_commit = run("git", "log", "-1", "--format=%h", capture=True).strip()
    if not description["plugin_version"].removesuffix("+").endswith("-" + short_commit):
        raise ValueError("Plugin metadata does not identify this source commit")
    for quiet, sparse in ((0, 400), (2100, 600)):
        with (work / f"patched-synthetic-{quiet}-{sparse}.csv").open("w") as log:
            subprocess.run([str(probe), str(module), "rtpgccbwe", "--expect-preserved-budget",
                            f"--quiet-ms={quiet}", f"--sparse-ms={sparse}"],
                           env=environment, check=True, stdout=log)
    # Repeat discovery without Rust or the build output directory on PATH.
    install = work / "installed" / "lib/gstreamer-1.0" / spec["module"]
    install.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(module, install)
    clean_environment = dict(environment, GST_PLUGIN_PATH_1_0=str(install.parent))
    clean_environment["PATH"] = os.pathsep.join(path for path in environment["PATH"].split(os.pathsep)
                                              if not (Path(path) / ("cargo.exe" if sdk else "cargo")).exists())
    installed = inspect_probe(probe, install, clean_environment)
    if installed["plugin_version"] != description["plugin_version"]:
        raise ValueError("Installed plugin differs from the tested build")
    write_json(work / "qualification.json", {"target": target, "description": description,
               "synthetic_feedback": True, "real_network_session": False,
               "stock_registry_replaced": True, "installed_without_cargo_on_path": True})
    return module, description, manifests, environment


def third_party_notices(destination, manifests, environment):
    documents = {}
    entries = []
    standalone_license = (ROOT / "net/rtp/LICENSE-MPL-2.0").read_bytes()
    for manifest, package in sorted(manifests.items()):
        found = {}
        folder = Path(manifest).parent
        for parent in (folder, *list(folder.parents)[:3]):
            for path in sorted(parent.iterdir()):
                if path.is_file() and NOTICE.match(path.name) and path.suffix.lower() not in (".pdf", ".png"):
                    found[path.name] = path.read_bytes()
            if any(name.lower().startswith(("license", "licence", "copying", "unlicense")) for name in found):
                break
        if not found:
            raise ValueError(f"No license material found for {package} ({manifest})")
        references = []
        for name, data in found.items():
            sha = hashlib.sha256(data).hexdigest()
            if data == standalone_license:
                references.append(f"{name}: {sha} (see the accompanying MPL-2.0 license file)")
                continue
            documents.setdefault(sha, data)
            references.append(f"{name}: {sha}")
        entries.append(package + "\n" + "\n".join(references))
    sysroot = Path(run("rustc", "--print", "sysroot", env=environment, capture=True).strip())
    docs = sysroot / "share/doc/rust"
    rust_files = [docs / "COPYRIGHT-library.html", *sorted((docs / "licenses").glob("*.txt"))]
    if not rust_files[0].is_file() or len(rust_files) == 1:
        raise ValueError("Install the matching rust-docs component to retain standard-library notices")
    for path in rust_files:
        data = path.read_bytes()
        sha = hashlib.sha256(data).hexdigest()
        documents.setdefault(sha, data)
        entries.append(f"Rust {CONFIG['rust_toolchain']} {path.relative_to(docs)}: {sha}")
    with destination.open("wb") as output:
        output.write(("GStreamer RTP plugin with Varinomics desktop-idle correction\n"
                      f"Source: {CONFIG['source_repository']} {source_commit()}\n"
                      f"Cargo.lock SHA-256: {digest(ROOT / 'Cargo.lock')}\n\n"
                      "The following packages were reported by this production Cargo build, including build tools.\n"
                      "The Rust distribution's complete standard-library notice material follows.\n"
                      "GStreamer/GLib shared runtime libraries are supplied separately by the application or OS.\n\n"
                      + "\n\n".join(entries) + "\n").encode())
        for sha, data in sorted(documents.items()):
            output.write(f"\n{'=' * 72}\nSHA-256: {sha}\nBEGIN VERBATIM NOTICE\n".encode())
            output.write(data)
            output.write(b"\nEND VERBATIM NOTICE\n")


def archive_files(destination, files, epoch):
    if destination.suffix == ".zip":
        import time
        timestamp = time.gmtime(max(epoch, 315532800))[:6]
        with zipfile.ZipFile(destination, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as archive:
            for name, path in sorted(files.items()):
                entry = zipfile.ZipInfo(name, timestamp)
                entry.external_attr = 0o100644 << 16
                entry.compress_type = zipfile.ZIP_DEFLATED
                archive.writestr(entry, path.read_bytes())
    else:
        with tarfile.open(destination, "w:xz") as archive:
            for name, path in sorted(files.items()):
                data = path.read_bytes()
                entry = tarfile.TarInfo(name)
                entry.size, entry.mode, entry.mtime = len(data), 0o644, epoch
                archive.addfile(entry, io.BytesIO(data))


def package(target, work, sdk, source_directory, output):
    clean_source()
    shared = json.loads((source_directory / "source.json").read_text())
    if shared != identity(source_commit(), shared["source"]):
        raise ValueError("Source archive identity differs from this build")
    if digest(source_directory / shared["source"]["archive"]) != shared["source"]["sha256"]:
        raise ValueError("Source archive checksum mismatch")
    module, description, manifests, environment = qualify(target, work, sdk)
    clean_source()
    stage = work / "package"
    stage.mkdir(exist_ok=True)
    spec = CONFIG["targets"][target]
    component = {**shared, "target": target, "gstreamer_version": description["gstreamer_version"],
                 "minimum_runtime": spec["minimum_runtime"],
                 "module": {"path": "lib/gstreamer-1.0/" + spec["module"], "sha256": digest(module),
                            "plugin_version": description["plugin_version"]}}
    write_json(stage / "component.json", component)
    third_party_notices(stage / "THIRD_PARTY_NOTICES.txt", manifests, environment)
    files = {component["module"]["path"]: module, "component.json": stage / "component.json",
             "THIRD_PARTY_NOTICES.txt": stage / "THIRD_PARTY_NOTICES.txt", "LICENSE-MPL-2.0": ROOT / "net/rtp/LICENSE-MPL-2.0"}
    output.mkdir(parents=True, exist_ok=True)
    name = f"gstrsrtp-{CONFIG['version']}-{target}" + (".zip" if sdk else ".tar.xz")
    epoch = int(run("git", "show", "-s", "--format=%ct", "HEAD", capture=True).strip())
    archive_files(output / name, files, epoch)
    write_json(output / f"{target}.json", {**component, "archive": name, "url": asset_url(name), "sha256": digest(output / name)})


def assemble(directory):
    shared = json.loads((directory / "source.json").read_text())
    if shared != identity(source_commit(), shared["source"]):
        raise ValueError("Source identity differs from the publisher checkout")
    artifacts = {}
    filenames = [shared["source"]["archive"]]
    for target, spec in CONFIG["targets"].items():
        package_info = json.loads((directory / f"{target}.json").read_text())
        if any(package_info[key] != value for key, value in shared.items()):
            raise ValueError(f"Source/version mismatch in {target} package")
        if package_info["target"] != target or package_info["minimum_runtime"] != spec["minimum_runtime"]:
            raise ValueError(f"Runtime/target mismatch in {target} package")
        if package_info["module"]["path"] != "lib/gstreamer-1.0/" + spec["module"]:
            raise ValueError(f"Unexpected module path: {target}")
        name = package_info["archive"]
        if Path(name).name != name or package_info["url"] != asset_url(name) or digest(directory / name) != package_info["sha256"]:
            raise ValueError(f"Archive identity/checksum mismatch: {target}")
        component = {key: value for key, value in package_info.items() if key not in ("archive", "url", "sha256")}
        path = directory / name
        if path.suffix == ".zip":
            with zipfile.ZipFile(path) as archive:
                members = archive.infolist()
                entries = {item.filename: archive.read(item) for item in members}
        else:
            with tarfile.open(path, "r:xz") as archive:
                members = archive.getmembers()
                if any(not item.isfile() for item in members):
                    raise ValueError(f"Non-file archive entry: {target}")
                entries = {item.name: archive.extractfile(item).read() for item in members}
        if len(entries) != len(members):
            raise ValueError(f"Duplicate archive entry: {target}")
        if set(entries) != {"component.json", "THIRD_PARTY_NOTICES.txt", "LICENSE-MPL-2.0", component["module"]["path"]}:
            raise ValueError(f"Unexpected package contents: {target}")
        if json.loads(entries["component.json"]) != component or hashlib.sha256(entries[component["module"]["path"]]).hexdigest() != component["module"]["sha256"]:
            raise ValueError(f"Module/manifest mismatch: {target}")
        artifacts[target] = {key: package_info[key] for key in ("archive", "url", "sha256", "module", "minimum_runtime", "gstreamer_version")}
        filenames.append(name)
    if digest(directory / filenames[0]) != shared["source"]["sha256"]:
        raise ValueError("Shared source checksum mismatch")
    write_json(directory / "release.json", {**shared, "artifacts": artifacts})
    filenames.append("release.json")
    (directory / "SHA256SUMS").write_text("".join(f"{digest(directory / name)}  {name}\n" for name in sorted(filenames)))
    filenames.append("SHA256SUMS")
    (directory / "assets.txt").write_text("".join(str((directory / name).resolve()) + "\n" for name in filenames))
    (directory / "release-notes.md").write_text(
        f"GStreamer RTP plugin {CONFIG['version']}.\n\n"
        f"Fork source: `{shared['source_commit']}`; upstream: `{shared['upstream_commit']}`.\n\n"
        "Windows x64 and Ubuntu 24.04-compatible Linux x64 packages passed the GCC unit regressions, "
        "synthetic TWCC/pacer comparisons against upstream, and installed-plugin discovery checks. "
        "These tests do not represent a physical LAN or encoder/capture qualification.\n\n"
        "Application builds consume these binaries without Rust/Cargo. Matching source, notices and SHA256SUMS are included.\n"
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    for name in ("source", "assemble"):
        command = commands.add_parser(name)
        command.add_argument("--output", type=Path, required=True)
    sdk = commands.add_parser("windows-sdk")
    sdk.add_argument("--output", type=Path, required=True)
    for name in ("build", "verify"):
        command = commands.add_parser(name)
        command.add_argument("--target", choices=CONFIG["targets"], required=True)
        command.add_argument("--work", type=Path, required=True)
        command.add_argument("--sdk", type=Path)
        if name == "build":
            command.add_argument("--source", type=Path, required=True)
            command.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    for key, value in vars(args).items():
        if isinstance(value, Path):
            setattr(args, key, value.resolve())
    if args.command == "source": prepare_source(args.output)
    elif args.command == "windows-sdk": windows_sdk(args.output)
    elif args.command == "verify": qualify(args.target, args.work, args.sdk)
    elif args.command == "build": package(args.target, args.work, args.sdk, args.source, args.output)
    else: assemble(args.output)


if __name__ == "__main__":
    main()
