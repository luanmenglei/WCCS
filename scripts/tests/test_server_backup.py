from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
import os
import subprocess
import tarfile
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch


spec = spec_from_file_location("backup", Path(__file__).resolve().parents[1] / "backup-server.py")
backup = module_from_spec(spec)
spec.loader.exec_module(backup)


class ServerBackupTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        self.args = SimpleNamespace(backup_root=root / "backups", config_dir=root / "etc",
                                    release_dir=root / "release", database="example", postgres_os_user=None)
        for path in [self.args.backup_root, self.args.config_dir, self.args.release_dir]:
            path.mkdir(mode=0o700)
        (self.args.config_dir / "server.json").write_text('{"synthetic":true}')
        (self.args.release_dir / "wccs-server").write_bytes(b"synthetic release")

    def create(self, *, interrupt=False):
        def process(args, **kwargs):
            if args[0] == "pg_dump":
                kwargs["stdout"].write(b"synthetic dump")
                if interrupt:
                    raise subprocess.CalledProcessError(1, args)
        with patch.object(subprocess, "check_output", return_value="22\n"), patch.object(subprocess, "run", process):
            return backup.create(self.args)

    def test_interrupted_dump_never_replaces_a_previous_backup(self):
        first = self.create()
        second = self.create()
        self.assertNotEqual(first, second)
        with self.assertRaises(subprocess.CalledProcessError):
            self.create(interrupt=True)
        partial, = set(self.args.backup_root.iterdir()) - {first, second}
        self.assertFalse((partial / backup.MARKER).exists())
        with self.assertRaises(ValueError):
            backup.verify(partial)
        for good in (first, second):
            backup.verify(good)
            with tarfile.open(good / "config.tar.gz") as archive:
                self.assertEqual(archive.extractfile("wccs/server.json").read(), b'{"synthetic":true}')

    def test_manifest_covers_every_member_and_its_own_truncation(self):
        directory = self.create()
        for name in (*backup.FILES, backup.MARKER):
            path = directory / name
            original = path.read_bytes()
            path.write_bytes(original[:-1])
            with self.assertRaises(ValueError):
                backup.verify(directory)
            path.write_bytes(original)
        backup.verify(directory)

    def test_pinned_manifest_distinguishes_two_valid_backups(self):
        first = self.create()
        pin = backup.digest(first / backup.MARKER)
        backup.verify(first, pin)
        (self.args.config_dir / "server.json").write_text('{"synthetic":2}')
        second = self.create()
        backup.verify(second)
        with self.assertRaises(ValueError):
            backup.verify(second, pin)

    def test_config_failure_after_dump_does_not_publish_checksum_list(self):
        with patch.object(tarfile.TarFile, "add", side_effect=OSError("read interrupted")):
            with self.assertRaises(OSError):
                self.create()
        partial, = self.args.backup_root.iterdir()
        self.assertTrue((partial / "database.dump").is_file())
        self.assertFalse((partial / backup.MARKER).exists())

    def test_backup_destination_inside_configuration_is_rejected(self):
        self.args.backup_root = self.args.config_dir
        with self.assertRaises(ValueError):
            self.create()
        self.assertEqual([p.name for p in self.args.config_dir.iterdir()], ["server.json"])

    def test_config_directory_link_is_not_treated_as_backed_up(self):
        target = self.args.config_dir / "elsewhere"
        if os.name == "nt":
            import _winapi
            _winapi.CreateJunction(str(self.args.release_dir), str(target))
        else:
            target.symlink_to(self.args.release_dir, target_is_directory=True)
        with self.assertRaises(ValueError):
            self.create()
        partial, = self.args.backup_root.iterdir()
        self.assertFalse((partial / backup.MARKER).exists())

    def test_credentials_are_not_forwarded_in_connection_strings(self):
        with patch.object(subprocess, "check_output") as query:
            for value in ("postgresql://example/database", "dbname=example"):
                self.args.database = value
                with self.assertRaises(ValueError):
                    self.create()
            query.assert_not_called()
