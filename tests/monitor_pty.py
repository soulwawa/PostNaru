"""Exercise the launcher on the isolated, already-running Compose fixture."""
import fcntl
import os
import pty
import select
import struct
import subprocess
import termios
import time


def session(steps, columns):
    pid, fd = pty.fork()
    if pid == 0:
        fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 24, columns, 0, 0))
        os.environ.update(TERM="xterm-256color", NO_COLOR="1")
        # Docker and the monitor must return the parent terminal to its original mode.
        os.execl("/bin/sh", "sh", "-c",
                 'before=$(stty -g); ./scripts/start.sh; rc=$?; '
                 '[ "$(stty -g)" = "$before" ] || exit 98; exit "$rc"')
    pending = b""
    try:
        for text, keys in steps:
            expected = text.encode()
            end = time.monotonic() + 30
            while expected not in pending:
                remaining = end - time.monotonic()
                if remaining <= 0 or not select.select([fd], [], [], remaining)[0]:
                    raise AssertionError(f"Missing terminal text: {text}")
                pending += os.read(fd, 65536)
            pending = pending.split(expected, 1)[1]
            if keys:
                os.write(fd, keys)
        end = time.monotonic() + 12
        while time.monotonic() < end:
            done, status = os.waitpid(pid, os.WNOHANG)
            if done:
                pid = 0
                assert os.waitstatus_to_exitcode(status) == 0, status
                return
            if select.select([fd], [], [], 0.1)[0]:
                try:
                    pending = (pending + os.read(fd, 65536))[-4096:]
                except OSError:
                    pass  # A terminal can close before waitpid reports the exit.
        raise AssertionError(f"Launcher did not exit: {pending[-1200:]!r}")
    finally:
        os.close(fd)
        if pid:
            try:
                os.kill(pid, 15)
            except ProcessLookupError:
                pass
            os.waitpid(pid, 0)


def running_bridge():
    bridge = subprocess.check_output(["docker", "compose", "ps", "--quiet", "bridge"], text=True).strip()
    return subprocess.check_output(["docker", "inspect", "--format", "{{.Id}} {{.State.StartedAt}}", bridge])


if __name__ == "__main__":
    assert os.environ["COMPOSE_PROJECT_NAME"].startswith("postnaru-test-")
    original_bridge = running_bridge()
    session([
        ("Ctrl+C 화면 닫기", b"\x03"),
        ("다시 보려면 ./scripts/start.sh", None),
    ], 82)
    assert running_bridge() == original_bridge
    session([
        ("Enter 알림 상세", b"\r"),
        ("진단 코드", None),
        ("network", None),
        ("Enter 접기", b"\r"),
        ("S 연동 종료", b"s"),
        ("[ › 계속 연동 ]", b"\r"),
        ("S 연동 종료", b"S"),
        ("[ › 계속 연동 ]", b"\x1b[C"),
        ("[ › 연동 종료 ]", b"\x1b"),
        ("S 연동 종료", b"s"),
        ("[ › 계속 연동 ]", b"\x03"),
        ("다시 보려면 ./scripts/start.sh", None),
    ], 38)
    assert running_bridge() == original_bridge, "Closing the screen must leave the same worker running"
    session([
        ("T 지금 재시도", b"t"),
        ("대기를 끝내고 지금 다시 확인합니다.", None),
        ("T 지금 재시도", b"\x03"),
        ("다시 보려면 ./scripts/start.sh", None),
    ], 82)
    assert running_bridge() == original_bridge, "Retry must wake the same worker"
    logs = subprocess.check_output(["docker", "compose", "logs", "--no-color", "bridge"], text=True)
    assert "120초 뒤에 다시 시도합니다." in logs, "Retry did not advance the network-isolated worker"
    session([
        ("S 연동 종료", b"s"),
        ("[ › 계속 연동 ]", b"\x1b[C"),
        ("[ › 연동 종료 ]", b"\r"),
        ("연동을 종료했습니다.", None),
    ], 82)
    print("Confirmed cancel, detach and service stop through the terminal launcher")
