"""Offline checks for the local-only trial setup helper (Python 3.11+)."""
import importlib.util
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parent.parent
SPEC = importlib.util.spec_from_file_location("setup", ROOT / "scripts/prepare-imap-test.py")
SETUP = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(SETUP)


class SetupTest(unittest.TestCase):
    def test_new_clone_prompts_for_both_accounts_without_creating_mail_state(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            example = ROOT / "config.imap.example.toml"
            (root / example.name).write_bytes(example.read_bytes())
            accounts = ["synthetic@naver.com", "synthetic@gmail.com"]
            with patch("builtins.input", side_effect=accounts), \
                 patch.object(SETUP.sys.stdin, "isatty", return_value=True), \
                 patch.object(SETUP.getpass, "getpass", side_effect=["test-naver", "aaaa bbbb cccc dddd"]):
                target = SETUP.prepare(root)
            config = SETUP.tomllib.loads(target.read_text())
            self.assertEqual([config["naver_account"], config["gmail_account"]], accounts)
            self.assertEqual(config["folders"], ["INBOX"])
            self.assertEqual(config["gmail_transport"], "imap")
            self.assertEqual((root / "secrets/naver-password").read_text(), "test-naver\n")
            self.assertEqual((root / "secrets/gmail-app-password").read_text(), "aaaabbbbccccdddd\n")
            self.assertEqual(list((root / "state-canary/gmail-imap").iterdir()), [])
            self.assertFalse((root / "config.toml").exists())

    def test_prepare_is_private_idempotent_and_preserves_existing_data(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "config.imap.example.toml").write_bytes((ROOT / "config.imap.example.toml").read_bytes())
            original = 'naver_account = "synthetic@naver.com"\ngmail_account = "synthetic@gmail.com"\n'
            (root / "config.toml").write_text(original)
            target = SETUP.prepare(root, True)
            before = target.read_bytes()
            config = SETUP.tomllib.loads(before.decode())
            self.assertEqual(config["gmail_transport"], "imap")
            self.assertEqual(config["gmail_account"], "synthetic@gmail.com")
            self.assertEqual(config["max_copies_per_cycle"], 3)
            self.assertEqual(target.stat().st_mode & 0o777, 0o600)
            state = root / "state-canary/gmail-imap"
            self.assertEqual(state.stat().st_mode & 0o777, 0o700)
            self.assertEqual(list(state.iterdir()), [])
            self.assertFalse((root / "secrets/gmail-app-password").exists())
            (state / "preserve").write_text("synthetic-state")
            SETUP.private_new(root / "secrets/naver-password", "synthetic-existing\n")
            SETUP.private_new(root / "secrets/gmail-oauth.json", "synthetic-oauth\n")
            grouped = "aaaa bbbb\u00a0cccc\u202fdddd"
            with patch.object(SETUP.sys.stdin, "isatty", return_value=True), patch.object(SETUP.getpass, "getpass", return_value=grouped) as prompt:
                SETUP.prepare(root)
                self.assertEqual(prompt.call_count, 1)
            self.assertEqual((root / "secrets/gmail-app-password").read_text(), "aaaabbbbccccdddd\n")
            self.assertEqual((root / "secrets/gmail-app-password").stat().st_mode & 0o777, 0o600)
            with patch.object(SETUP.getpass, "getpass", side_effect=AssertionError("must not ask again")):
                SETUP.prepare(root)
            self.assertEqual(target.read_bytes(), before)
            self.assertEqual((root / "config.toml").read_text(), original)
            self.assertEqual((state / "preserve").read_text(), "synthetic-state")
            self.assertEqual((root / "secrets/gmail-oauth.json").read_text(), "synthetic-oauth\n")
            self.assertEqual((root / "secrets/naver-password").read_text(), "synthetic-existing\n")

    def test_insecure_or_symlink_secret_is_rejected_without_overwrite(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "config.imap.example.toml").write_bytes((ROOT / "config.imap.example.toml").read_bytes())
            SETUP.prepare(root, True)
            password = root / "secrets/gmail-app-password"
            password.write_text("synthetic")
            password.chmod(0o644)
            with self.assertRaises(ValueError):
                SETUP.prepare(root, True)
            self.assertEqual(password.read_text(), "synthetic")
            password.unlink()
            password.symlink_to(root / "config.imap-test.toml")
            with self.assertRaises(ValueError):
                SETUP.prepare(root, True)


if __name__ == "__main__":
    unittest.main()
