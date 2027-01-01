"""Package the standalone server or the Desktop pair."""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import tarfile
import zipfile


def package(stage: Path, archive: Path, desktop: bool, license_file: Path):
    suffix = ".exe" if archive.suffix == ".zip" else ""
    server = stage / ("savfox-server" + suffix)
    files = {server.name: server}
    if desktop:
        name = "savfox-desktop" + suffix
        files = {name: stage / name, server.name: server}
    files["LICENSE-APACHE"] = license_file
    for name, src in files.items():
        if src.is_symlink() or not src.is_file() or src.stat().st_size == 0:
            raise ValueError(f"Invalid release input {src}")
        if desktop and src.stat().st_size > (65536 if name == "LICENSE-APACHE" else 1024**3):
            raise ValueError(f"{name} exceeds the Desktop updater entry size limit")
    if suffix:
        with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED) as bundle:
            for name, src in files.items():
                bundle.write(src, name)
    else:
        with tarfile.open(archive, "w:gz", format=tarfile.USTAR_FORMAT) as bundle:
            for name, src in files.items():
                bundle.add(src, arcname=name, recursive=False)
    if desktop and archive.stat().st_size > 1024**3:
        raise ValueError("Desktop archive exceeds the updater size limit")
    with archive.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    archive.with_suffix(archive.suffix + ".sha256").write_text(
        f"{digest}  {archive.name}\n", encoding="ascii"
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("target")
    parser.add_argument("archive", type=Path)
    parser.add_argument("--desktop", action="store_true")
    args = parser.parse_args()
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"]
    ))
    stage = Path(metadata["target_directory"]) / args.target / "release"
    package(stage, args.archive, args.desktop, Path("LICENSE-APACHE"))
