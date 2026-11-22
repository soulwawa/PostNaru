#!/usr/bin/env python3
"""Prepare a separate IMAP trial; no network, mail writes, activation, or service startup."""
import argparse
import datetime
import getpass
import json
import os
from pathlib import Path
import stat
import sys
import tomllib


def private_dir(path):
    path.mkdir(mode=0o700, exist_ok=True)
    if path.is_symlink() or not path.is_dir() or path.stat().st_mode & 0o077:
        raise ValueError(f"비공개 디렉터리가 필요합니다: {path}")


def private_new(path, text):
    with os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as file:
        file.write(text)
        file.flush()
        os.fsync(file.fileno())


def prepare(root, prepare_only=False):
    for directory in [root / "secrets", root / "state-canary", root / "state-canary/gmail-imap"]:
        private_dir(directory)
    target = root / "config.imap-test.toml"
    if not target.exists():
        config = tomllib.loads((root / "config.imap.example.toml").read_text())
        existing = root / "config.toml"
        if existing.exists():
            previous = tomllib.loads(existing.read_text())
            for field in ["naver_account", "gmail_account"]:
                config[field] = previous[field]
        elif not prepare_only:
            config["naver_account"] = input("네이버 메일 주소: ").strip()
            config["gmail_account"] = input("Gmail 주소: ").strip()
        config["gmail_label"] += "-" + datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%d-%H%M%S")
        private_new(target, "\n".join(f"{key} = {json.dumps(value, ensure_ascii=False)}" for key, value in config.items()) + "\n")
    if not (root / ".env").exists():
        private_new(root / ".env", f"POSTNARU_UID={os.getuid()}\nPOSTNARU_GID={os.getgid()}\n")
    for filename, label in [("naver-password", "네이버 앱 비밀번호"), ("gmail-app-password", "Google 앱 비밀번호")]:
        path = root / "secrets" / filename
        if path.is_symlink():
            raise ValueError(f"비밀 파일에 심볼릭 링크를 사용할 수 없습니다: {path}")
        if path.exists():
            if path.is_symlink() or not stat.S_ISREG(path.stat().st_mode) or path.stat().st_mode & 0o077 or path.stat().st_size == 0:
                raise ValueError(f"비어 있지 않은 0600 비밀 파일이 필요합니다: {path}")
        elif not prepare_only:
            if not sys.stdin.isatty():
                raise ValueError("비밀번호 입력은 로컬 터미널에서 실행하세요.")
            hint = "네 글자씩 띄운 그대로 붙여넣기, 입력 숨김" if filename == "gmail-app-password" else "입력 숨김"
            password = getpass.getpass(f"{label} ({hint}): ")
            if filename == "gmail-app-password":
                password = password.translate(str.maketrans("", "", " \u00a0\u202f"))
                if len(password) != 16 or not password.isascii() or not password.isalnum():
                    raise ValueError("Google 앱 비밀번호 16자리를 입력하세요.")
            if not password or any(ord(c) < 32 or ord(c) == 127 for c in password):
                raise ValueError("앱 비밀번호 형식이 잘못되었습니다.")
            private_new(path, password + "\n")
    return target


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--prepare-only", action="store_true", help="설정·폴더만 준비, 비밀번호 입력 생략")
    args = parser.parse_args()
    try:
        path = prepare(Path(__file__).resolve().parent.parent, args.prepare_only)
        print(f"시험 설정 준비: {path}")
        print("연결 검사: docker compose -f compose.imap-test.yaml run --rm imap-test check")
        print("실제 연결·메일 변경·활성화는 실행하지 않았습니다.")
    except (ValueError, OSError, EOFError) as error:
        print(f"준비 실패: {error}", file=sys.stderr)
        sys.exit(1)
