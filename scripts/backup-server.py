"""Create and verify pre-upgrade WCCS backups. Requires Python 3.11+."""

import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tarfile
import tempfile


FILES = ("database.dump", "config.tar.gz", "release.json")
MARKER = "SHA256SUMS"


def digest(path):
    if not stat.S_ISREG(path.lstat().st_mode):
        raise ValueError(f"需要普通文件 {path.name}")
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def checksums(directory):
    return "".join(f"{digest(directory / name)}  {name}\n" for name in FILES).encode("ascii")


def verify(directory, expected_sha256=None):
    marker = directory / MARKER
    if not marker.is_file() or marker.is_symlink():
        raise ValueError("备份未完成或缺少校验清单")
    with marker.open("rb") as stream:
        length = sum(64 + 2 + len(name) + 1 for name in FILES)
        manifest = stream.read(length + 1)
    if len(manifest) != length:
        raise ValueError("校验清单不完整")
    if expected_sha256 is not None and hashlib.sha256(manifest).hexdigest() != expected_sha256.lower():
        raise ValueError("备份清单与运维记录的 SHA-256 不一致")
    if manifest != checksums(directory):
        raise ValueError("备份文件与校验清单不一致")


def sync_directory(path):
    if os.name == "posix":
        fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)


def add_config(archive, path, member):
    info = path.lstat()
    if getattr(info, "st_file_attributes", 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT:
        raise ValueError(f"配置备份遇到重解析点 {member}")
    if stat.S_ISDIR(info.st_mode):
        archive.add(path, arcname=member, recursive=False)
        for child in sorted(path.iterdir()):
            add_config(archive, child, member + "/" + child.name)
    elif stat.S_ISREG(info.st_mode):
        archive.add(path, arcname=member, recursive=False)
    else:
        raise ValueError(f"配置备份遇到链接或特殊文件 {member}")


def create(args):
    if not args.database or "=" in args.database or "://" in args.database:
        raise ValueError("--database 只接受数据库名称，连接参数由 PostgreSQL 环境提供")
    root = args.backup_root.resolve(strict=True)
    config = args.config_dir.resolve(strict=True)
    release = args.release_dir.resolve(strict=True)
    if root.is_relative_to(config) or not (config / "server.json").is_file():
        raise ValueError("须指定含 server.json 的配置目录，并将备份保存在目录之外")
    if os.name == "posix" and (root.stat().st_uid != os.geteuid() or root.stat().st_mode & 0o022):
        raise ValueError("备份根目录须由当前用户持有，且只有该用户可写")
    server_hash = digest(release / "wccs-server")
    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    directory = Path(tempfile.mkdtemp(prefix=f"wccs-{stamp}-", dir=root))
    print(f"本次备份目录 {directory}", file=sys.stderr)
    db_user = ["runuser", "-u", args.postgres_os_user, "--"] if args.postgres_os_user else []
    schema = subprocess.check_output(
        [*db_user, "psql", "-XAt", "-v", "ON_ERROR_STOP=1", "-d", args.database,
         "-c", "SELECT version FROM schema_version"], text=True,
    ).strip()
    if not schema.isascii() or not schema.isdecimal():
        raise ValueError("无法取得唯一数据库版本")
    with (directory / "database.dump").open("xb") as dump:
        subprocess.run([*db_user, "pg_dump", "-Fc", "-d", args.database], stdout=dump, check=True)
    subprocess.run(["pg_restore", "--list", directory / "database.dump"], stdout=subprocess.DEVNULL, check=True)
    with tarfile.open(directory / "config.tar.gz", "x:gz") as archive:
        add_config(archive, config, "wccs")
    with (directory / "release.json").open("x", encoding="utf-8") as stream:
        json.dump({"release": str(release), "server_sha256": server_hash, "schema_version": int(schema)}, stream)
    manifest = checksums(directory)
    for name in FILES:
        with (directory / name).open("rb+") as stream:
            os.fsync(stream.fileno())
    pending = directory / "SHA256SUMS.partial"
    with pending.open("xb") as stream:
        stream.write(manifest)
        stream.flush()
        os.fsync(stream.fileno())
    sync_directory(directory)
    sync_directory(root)
    pending.rename(directory / MARKER)
    sync_directory(directory)
    return directory


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    backup = commands.add_parser("create")
    for option in ("backup-root", "config-dir", "release-dir"):
        backup.add_argument("--" + option, type=Path, required=True)
    backup.add_argument("--database", required=True)
    backup.add_argument("--postgres-os-user")
    check = commands.add_parser("verify")
    check.add_argument("directory", type=Path)
    check.add_argument("--manifest-sha256")
    args = parser.parse_args()
    if args.command == "create":
        os.umask(0o077)
        print(create(args))
    else:
        verify(args.directory, args.manifest_sha256)
        print("备份校验通过")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.CalledProcessError, tarfile.TarError) as exc:
        sys.exit(str(exc))
