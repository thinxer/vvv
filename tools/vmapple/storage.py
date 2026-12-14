"""Provision one private writable image pair per named vvv session."""

import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tempfile


def identity(path):
    info = path.stat()
    if not stat.S_ISREG(info.st_mode):
        raise ValueError(f"Expected a raw file at {path}")
    return [str(path.resolve()), info.st_size, info.st_mtime_ns]


def sync_dir(path):
    fd = os.open(path, os.O_DIRECTORY | os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def provision(dest, disk, aux):
    sources = {"disk": disk, "aux": aux}
    expected = {name: identity(path) for name, path in sources.items()}
    dest.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    if not dest.exists():
        tmp = Path(tempfile.mkdtemp(prefix=".initializing-", dir=dest.parent))
        try:
            for name, source in sources.items():
                target = tmp / name
                subprocess.run(["cp", "--reflink=auto", "--sparse=always", "--",
                                source, target], check=True)
                target.chmod(0o600)
                with target.open("rb") as f:
                    os.fsync(f.fileno())
                if identity(source) != expected[name]:
                    raise ValueError(f"Base image changed during import: {source}")
            with (tmp / "sources.json").open("x") as f:
                json.dump(expected, f)
                f.flush()
                os.fsync(f.fileno())
            sync_dir(tmp)
            tmp.rename(dest)
            sync_dir(dest.parent)
        finally:
            if tmp.exists():
                shutil.rmtree(tmp)
    if json.loads((dest / "sources.json").read_text()) != expected:
        raise ValueError(f"Different base images for {dest}. Use a new session name.")
    for name, source in sources.items():
        target = dest / name
        info = target.lstat()
        if (not stat.S_ISREG(info.st_mode) or info.st_nlink != 1
                or info.st_size != expected[name][1] or source.samefile(target)):
            raise ValueError(f"Invalid private image at {target}")
    return dest
