"""Unix PTY tests: cargo build && python3 tests/tui_smoke.py."""
import fcntl
import json
import os
from pathlib import Path
import pty
import select
import sqlite3
import struct
import subprocess
import tempfile
import termios
import time

ROOT = Path(__file__).resolve().parents[1]
BINARY = Path(os.environ.get("IOT_POWER_BINARY", ROOT / "target/debug/iot-power-tui")).resolve()


def run_tui(arguments, actions, timeout=15):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 32, 140, 0, 0))
    before = termios.tcgetattr(slave)
    process = subprocess.Popen(
        [str(BINARY), *arguments], stdin=slave, stdout=slave, stderr=slave,
        env={**os.environ, "TERM": "xterm-256color"},
    )
    started = time.monotonic()
    output = bytearray()
    try:
        while process.poll() is None:
            if select.select([master], [], [], 0.02)[0]:
                output.extend(os.read(master, 65536))
            elapsed = time.monotonic() - started
            while actions and elapsed >= actions[0][0]:
                action = actions.pop(0)[1]
                if callable(action):
                    action(master, output)
                else:
                    os.write(master, action)
            if elapsed > timeout:
                raise AssertionError("TUI did not exit within timeout")
        while select.select([master], [], [], 0)[0]:
            output.extend(os.read(master, 65536))
        assert before == termios.tcgetattr(slave), "Terminal settings not restored"
        assert b"\x1b[?1049l" in output, "Alternate screen not restored"
        return process.returncode, output
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
        os.close(master)
        os.close(slave)


def rows(database):
    with sqlite3.connect(database) as connection:
        return connection.execute(
            "SELECT accepted_count,saved_count,outcome,ended_at FROM sessions"
        ).fetchone()


def pending(parent):
    return list((parent / "pending").glob("*/*.db"))


def saved(parent):
    return sorted((parent / "sessions").glob("*/*.db"))


def main():
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        args = ["--mock", "--data-dir", str(root)]
        observed = []

        def check_unsaved(_, output):
            assert not saved(root)
            captures = pending(root)
            assert len(captures) == 1
            observed.append((captures[0], rows(captures[0]), len(output)))

        code, output = run_tui(
            args,
            [(0.3, b"1]3[2r"), (0.7, b"q"), (1.0, check_unsaved),
             (1.4, check_unsaved), (1.5, b"\x1b"), (1.8, b"s"), (2.2, check_unsaved),
             (2.3, b"\x1b"), (2.7, check_unsaved), (2.9, b"s"), (3.4, b"new\r"),
             (4.1, b"\x03"), (4.3, b"\x1b[A"), (4.5, b"\r"),
             (4.8, b"q"), (5.1, b"\x1b[B"), (5.3, b"\x1b[A"), (5.5, b"\r")],
        )
        assert code == 0, output[-3000:]
        assert len(observed) == 4
        assert observed[0][1][1] == observed[1][1][1] == 0
        assert observed[1][2] > observed[0][2]
        assert observed[2][:2] == observed[3][:2] and observed[2][1][1] > 0
        sessions = [rows(db) for db in saved(root)]
        assert len(sessions) == 2, sessions
        assert all(a == s and a > 0 and o == "complete" and e for a, s, o, e in sessions)
        assert b"sessions=2" in output and f"saved={sum(row[1] for row in sessions)} ".encode() in output
        assert not pending(root)
        print("PASS continued capture, stop/cancel, rotate, save, cumulative totals")

        code, output = run_tui(args, [(0.6, b"q"), (0.9, b"\x1b[B\r")])
        assert code == 0 and [rows(db) for db in saved(root)] == sessions
        assert not pending(root)
        print("PASS discard preserves historical sessions")

        changed = root / "changed"
        code, output = run_tui(
            ["--mock", "--data-dir", str(changed)],
            [(0.4, b"c"), (0.6, b"\x1b"), (0.8, b"c"), (1.0, b"10M\t1\r"),
             (2.4, b"q"), (2.6, b"y")],
        )
        assert code == 0, output[-3000:]
        segments = saved(changed)
        assert len(segments) == 2 and segments[0].parent == segments[1].parent
        for db, expected in zip(segments, (10000, 1)):
            with sqlite3.connect(db) as connection:
                rate, accepted, count, represented, outcome = connection.execute(
                    "SELECT sample_rate_hz,accepted_count,saved_count,saved_source_count,outcome FROM sessions"
                ).fetchone()
            assert rate == expected and accepted == represented and outcome == "complete"
            if rate == 1:
                assert count < accepted
        print("PASS reconfiguration publishes both segments together")

        blocked = root / "blocked"
        blocked.mkdir()
        (blocked / "sessions").touch()

        def unblock(_, output):
            assert len(pending(blocked)) == 1 and rows(pending(blocked)[0])[1] > 0
            (blocked / "sessions").unlink()

        code, output = run_tui(
            ["--mock", "--data-dir", str(blocked)],
            [(0.6, b"q"), (0.9, b"y"), (1.7, unblock), (2.0, b"\r")],
        )
        assert code == 0 and len(saved(blocked)) == 1 and not pending(blocked), output[-3000:]
        print("PASS failed save preserves cache and retries without duplication")

        replay = root / "fault.jsonl"
        measurement = {"timestamp": "2026-01-01T00:00:00Z", "device_id": "synthetic",
                       "voltage_v": 5, "current_a": 0.1, "power_w": 0.5,
                       "energy_wh": 0, "status": "test", "raw": []}
        replay.write_text(json.dumps(measurement) + "\ninvalid json\n")
        fault_target = root / "fault"
        code, output = run_tui(
            ["--replay", str(replay), "--data-dir", str(fault_target)],
            [(0.7, b"q"), (1.0, b"y")],
        )
        assert code == 1 and rows(saved(fault_target)[0])[:3] == (1, 1, "incomplete"), output[-3000:]
        print("PASS faulted capture can be saved with incomplete status")

        empty = root / "empty.jsonl"
        empty.touch()
        empty_target = root / "empty"
        code, output = run_tui(
            ["--replay", str(empty), "--data-dir", str(empty_target)], [(0.5, b"q")],
        )
        assert code == 0 and not saved(empty_target) and not pending(empty_target)
        print("PASS empty capture exits without save dialog")

    result = subprocess.run([str(BINARY)], capture_output=True, check=False)
    assert result.returncode == 2
    print("PASS explicit source validation")


if __name__ == "__main__":
    main()
