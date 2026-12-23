#!/usr/bin/env python3
"""Validate release payloads and their binary architecture without executing them."""
import argparse
import pathlib
import re
import stat
import struct
import subprocess
import tarfile
import zipfile

UNIX_BINARIES = {"jcode-desktop", "jcode", "jcode-harness-api-bridge"}
# Windows (OiiO) package: must match jcode-desktop-updater's WINDOWS_FILES
# and scripts/package-windows-cn.ps1 exactly (5 files), all directly under a
# single archive root (``archive_root/name``). The updater also tolerates the
# optional jcode-weixin-bridge.exe companion (installer packages); anything
# else, nested paths, duplicate paths, or a wrong/missing root is rejected,
# mirroring archive.rs. The green zip produced by package-windows-cn.ps1
# itself contains only the 5 required files.
WINDOWS_BINARIES = {"OiiO", "jcode", "jcode-harness-api-bridge"}
OPTIONAL_WINDOWS = {"jcode-weixin-bridge.exe"}
EXPECTED_UNIX = UNIX_BINARIES | {"jcode.desktop", "jcode.png"}
EXPECTED_WINDOWS = {name + ".exe" for name in WINDOWS_BINARIES} | {"OiiO.png", "OiiO.exe.manifest"}
# Inside a .deb fsys tar the payload lives at fixed usr/... paths instead of
# under a single archive root; every other file path is unexpected there.
DEB_PATHS = {
    "usr/bin/jcode-desktop": "jcode-desktop",
    "usr/bin/jcode": "jcode",
    "usr/bin/jcode-harness-api-bridge": "jcode-harness-api-bridge",
    "usr/share/applications/jcode.desktop": "jcode.desktop",
    "usr/share/icons/hicolor/1024x1024/apps/jcode.png": "jcode.png",
}
DEB_DIRS = {
    "/".join(path.split("/")[:i])
    for path in DEB_PATHS
    for i in range(1, len(path.split("/")))
}
TARGETS = {
    "x86_64-unknown-freebsd": ("ELF", 62, None),
    "x86_64-unknown-linux-gnu": ("ELF", 62, "amd64"),
    "aarch64-unknown-linux-gnu": ("ELF", 183, "arm64"),
    "x86_64-pc-windows-msvc": ("PE", 0x8664, None),
    "aarch64-pc-windows-msvc": ("PE", 0xAA64, None),
}


def filename_target(artifact):
    match = re.fullmatch(r"(?:Jcode|oiio)-[0-9]+\.[0-9]+\.[0-9]+(?:[.-][0-9A-Za-z.-]+)?-(linux|windows|freebsd)-(x86_64|aarch64|amd64|arm64)(\.tar\.gz|\.deb|\.zip)", artifact.name)
    if not match:
        return None
    platform, arch, suffix = match.groups()
    if platform == "freebsd" and arch == "x86_64" and suffix == ".tar.gz":
        return "x86_64-unknown-freebsd"
    if platform == "linux" and ((suffix == ".tar.gz" and arch in ("x86_64", "aarch64")) or (suffix == ".deb" and arch in ("amd64", "arm64"))):
        return ("x86_64" if arch in ("x86_64", "amd64") else "aarch64") + "-unknown-linux-gnu"
    if platform == "windows" and suffix == ".zip" and arch in ("x86_64", "aarch64"):
        return arch + "-pc-windows-msvc"
    return None


def archive_root_for(artifact):
    """The single top-level directory a release archive must use, when the
    artifact filename identifies it (e.g. oiio-1.2.3-windows-x86_64.zip ->
    oiio-1.2.3-windows-x86_64). Returns None for opaque filenames, in which
    case the root is inferred from the entries and must still be unique."""
    if filename_target(artifact) is None:
        return None
    for suffix in (".tar.gz", ".zip", ".deb"):
        if artifact.name.endswith(suffix):
            return artifact.name[: -len(suffix)]
    return None


def member_size(member):
    size = getattr(member, "file_size", None)
    if size is None:
        size = getattr(member, "size", None)
    return size


def check_binary(name, member, open_member, target):
    with open_member(member) as stream:
        try:
            verify_binary(stream, target)
        except ValueError as error:
            raise ValueError(f"{name}: {error}") from error


def verify_binary(stream, target):
    kind, machine, _ = TARGETS[target]
    header = stream.read(64)
    if kind == "ELF":
        if len(header) < 64 or header[:6] != b"\x7fELF\x02\x01":
            raise ValueError("expected a 64-bit little-endian ELF header")
        actual = struct.unpack_from("<H", header, 18)[0]
    else:
        if len(header) < 64 or header[:2] != b"MZ":
            raise ValueError("expected a PE DOS header")
        offset = struct.unpack_from("<I", header, 60)[0]
        if offset < 64:
            raise ValueError("invalid PE header offset")
        stream.seek(offset)
        pe = stream.read(26)
        if len(pe) != 26 or pe[:4] != b"PE\0\0" or pe[24:26] != b"\x0b\x02":
            raise ValueError("expected a 64-bit PE header")
        actual = struct.unpack_from("<H", pe, 4)[0]
    if actual != machine:
        raise ValueError(f"architecture mismatch: machine 0x{actual:04x}, expected 0x{machine:04x} for {target}")


def verify_members(members, open_member, target, windows=False, expected_root=None, deb=False):
    # members yields (name, member, kind) with kind in {"file", "dir", "other"}.
    # Mirrors jcode-desktop-updater archive.rs: exactly one archive root,
    # files only at ``{archive_root}/{name}``, no unexpected/duplicate/empty
    # payloads, no links or special files masquerading as payload.
    if deb:
        found_deb = set()
        for name, member, kind in members:
            raw = name.replace("\\", "/")
            normalized = raw
            while normalized.startswith("./"):
                normalized = normalized[2:]
            if kind == "dir":
                dir_path = normalized.rstrip("/")
                if dir_path in ("", ".") or dir_path in DEB_DIRS:
                    continue
                raise ValueError(f"unexpected path: {name}")
            if kind != "file" or normalized not in DEB_PATHS:
                raise ValueError(f"unexpected path: {name}")
            basename = DEB_PATHS[normalized]
            if basename in found_deb:
                raise ValueError(f"duplicate payload: {name}")
            if member_size(member) == 0:
                raise ValueError(f"empty payload: {name}")
            found_deb.add(basename)
            if basename in UNIX_BINARIES:
                check_binary(normalized, member, open_member, target)
        missing_deb = EXPECTED_UNIX - found_deb
        if missing_deb:
            raise ValueError(f"missing {', '.join(sorted(missing_deb))}")
        return
    expected = EXPECTED_WINDOWS if windows else EXPECTED_UNIX
    allowed = (EXPECTED_WINDOWS | OPTIONAL_WINDOWS) if windows else EXPECTED_UNIX
    binaries = ({name + ".exe" for name in WINDOWS_BINARIES} | OPTIONAL_WINDOWS) if windows else UNIX_BINARIES
    found = set()
    inferred_root = expected_root
    root_dirs_seen = set()
    for name, member, kind in members:
        raw = name.replace("\\", "/") if windows else name
        if kind == "dir":
            dir_path = raw[:-1] if raw.endswith("/") else raw
            parts = dir_path.split("/") if dir_path else []
            if len(parts) != 1 or parts[0] in ("", ".", ".."):
                raise ValueError(f"unexpected path: {raw}")
            top = parts[0]
            if inferred_root is not None and top != inferred_root:
                raise ValueError(f"unexpected path: {raw}")
            if top in root_dirs_seen and not windows:
                raise ValueError(f"duplicate payload: {raw}")
            root_dirs_seen.add(top)
            inferred_root = top
            continue
        if kind != "file":
            raise ValueError(f"unexpected path: {raw}")
        parts = raw.split("/")
        if len(parts) != 2 or parts[0] in ("", ".", "..") or parts[1] not in allowed:
            raise ValueError(f"unexpected path: {raw}")
        root, basename = parts
        if inferred_root is not None and root != inferred_root:
            raise ValueError(f"unexpected path: {raw}")
        inferred_root = root
        if basename in found:
            raise ValueError(f"duplicate payload: {raw}")
        if member_size(member) == 0:
            raise ValueError(f"empty payload: {raw}")
        found.add(basename)
        if basename in binaries:
            check_binary(raw, member, open_member, target)
    missing = expected - found
    if missing:
        raise ValueError(f"missing {', '.join(sorted(missing))}")


def tar_members(archive):
    for member in archive:
        kind = "dir" if member.isdir() else "file" if member.isfile() else "other"
        yield member.name, member, kind


def verify_tar(archive, target, deb=False):
    # Symlinks, directories (other than the root / deb prefix dirs) and
    # special files must not masquerade as bundled files.
    verify_members(tar_members(archive), archive.extractfile, target, deb=deb)


def verify(artifact, target):
    labeled_target = filename_target(artifact)
    if labeled_target and labeled_target != target:
        raise ValueError(f"filename architecture {labeled_target} does not match --target {target}")
    if artifact.name.endswith(".tar.gz"):
        if TARGETS[target][0] != "ELF":
            raise ValueError("Unix archive requires an ELF target")
        with tarfile.open(artifact) as archive:
            verify_members(tar_members(archive), archive.extractfile, target, expected_root=archive_root_for(artifact))
    elif artifact.suffix == ".zip":
        if TARGETS[target][0] != "PE":
            raise ValueError("Windows archive requires a Windows target")
        with zipfile.ZipFile(artifact) as archive:
            def zip_members():
                for entry in archive.infolist():
                    mode = (entry.external_attr >> 16) & 0xFFFF
                    if stat.S_ISLNK(mode):
                        kind = "other"
                    elif entry.is_dir():
                        kind = "dir"
                    else:
                        kind = "file"
                    yield entry.filename, entry, kind
            verify_members(zip_members(), archive.open, target, windows=True, expected_root=archive_root_for(artifact))
    elif artifact.suffix == ".deb":
        if TARGETS[target][2] is None:
            raise ValueError("Debian package requires a Linux target")
        arch = subprocess.check_output(["dpkg-deb", "--field", str(artifact), "Architecture"], text=True).strip()
        if arch != TARGETS[target][2]:
            raise ValueError(f"Debian Architecture {arch!r} does not match {target}")
        # Stream the payload instead of buffering all three release binaries.
        command = ["dpkg-deb", "--fsys-tarfile", str(artifact)]
        with subprocess.Popen(command, stdout=subprocess.PIPE) as process:
            try:
                with process.stdout:
                    with tarfile.open(fileobj=process.stdout, mode="r|") as archive:
                        verify_tar(archive, target, deb=True)
                    while process.stdout.read(65536):
                        pass
                if process.wait():
                    raise subprocess.CalledProcessError(process.returncode, command)
            finally:
                if process.poll() is None:
                    process.terminate()
    else:
        raise ValueError("expected .tar.gz, .zip, or .deb")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("artifact", type=pathlib.Path)
    parser.add_argument("--target", choices=TARGETS, help="Rust target triple (otherwise inferred from the release filename)")
    args = parser.parse_args()
    target = args.target or filename_target(args.artifact)
    if target is None:
        parser.error("--target is required when the release filename does not identify a supported target")
    try:
        verify(args.artifact, target)
    except (ValueError, OSError, tarfile.TarError, zipfile.BadZipFile, subprocess.CalledProcessError) as error:
        parser.exit(1, f"{args.artifact}: {error}\n")
    print(f"verified {args.artifact} ({target})")


if __name__ == "__main__":
    main()
