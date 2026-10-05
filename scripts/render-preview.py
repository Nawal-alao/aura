#!/usr/bin/env python3
"""Render `aura-tui --preview` in a pty and print the resulting screen.

The TUI paints into the alternate screen, so the raw byte stream is unreadable
on its own. This gives the pty a real window size, drives the emulator, and
prints what a user would actually see.

usage: render-preview.py [--keys jjk] [--rows 34] [--cols 120] [--no-follow]
"""
import argparse
import fcntl
import os
import pty
import select
import shutil
import struct
import sys
import termios
import time

import pyte


def run(argv, rows, cols, keys, settle=1.2):
    cmd = ["./target/debug/aura-tui", *argv]
    env = dict(
        os.environ,
        TERM="xterm-256color",
        # Keep the tracer off the screen so the capture is only the TUI.
        RUST_LOG="aura_tui=off,aura_tui::client=off",
    )
    for noisy in ("COLUMNS", "LINES"):
        env.pop(noisy, None)

    pid, fd = pty.fork()
    if pid == 0:
        os.chdir(os.path.dirname(os.path.dirname(os.path.abspath(__file__))) or ".")
        os.execve(cmd[0], cmd, env)

    fcntl.ioctl(
        fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0)
    )
    os.set_blocking(fd, False)

    screen = pyte.Screen(cols, rows)
    stream = pyte.Stream(screen)

    def pump(seconds):
        end = time.time() + seconds
        while time.time() < end:
            r, _, _ = select.select([fd], [], [], 0.1)
            if not r:
                continue
            try:
                data = os.read(fd, 65536)
            except OSError:
                return False
            if not data:
                return False
            stream.feed(data.decode("utf-8", "replace"))
        return True

    pump(settle)
    for key in keys:
        os.write(fd, key.encode())
        pump(0.25)
    pump(0.4)

    # Leave Insert mode first, otherwise the final `q` is typed into the composer
    # instead of quitting and the capture ends mid-sentence.
    os.write(fd, b"\x1b")
    pump(0.2)
    os.write(fd, b"q")
    pump(0.6)
    try:
        os.close(fd)
    except OSError:
        pass
    try:
        os.waitpid(pid, 0)
    except ChildProcessError:
        pass
    return screen


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--keys", default="")
    parser.add_argument("--rows", type=int, default=34)
    parser.add_argument("--cols", type=int, default=120)
    parser.add_argument("--no-follow", action="store_true")
    args = parser.parse_args()

    argv = ["--preview"] + (["--no-follow"] if args.no_follow else [])
    keys = list(args.keys)
    screen = run(argv, args.rows, args.cols, keys)

    width = shutil.get_terminal_size((args.cols, args.rows)).columns
    lines = screen.display
    while lines and not lines[-1].strip():
        lines.pop()

    bar = "─" * min(args.cols, 120)
    print(f"┌{bar}┐")
    for line in lines:
        print("│" + line.ljust(args.cols - 2)[: args.cols - 2] + "│")
    print(f"└{bar}┘")
    if screen.cursor.y < len(lines):
        row = screen.buffer[screen.cursor.y]
        col = min(screen.cursor.x, args.cols - 3)
        ch = row[col].data or " "
        print(f"\ncursor at row {screen.cursor.y + 1}, col {col + 1}: {ch!r}")
    return 0


if __name__ == "__main__":
    sys.exit(main())