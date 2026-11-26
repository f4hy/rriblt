"""Keep demos/setsync working: run it end to end over a local subprocess."""

import os
import subprocess
import sys

import pytest

DEMO = os.path.join(os.path.dirname(__file__), "..", "demos", "setsync")
sys.path.insert(0, DEMO)
import setsync  # noqa: E402


def write(root, rel, data=b"", mtime=1_700_000_000):
    p = root / rel
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_bytes(data)
    os.utime(p, (mtime, mtime))


@pytest.fixture
def trees(tmp_path):
    a, b = tmp_path / "a", tmp_path / "b"
    for root in (a, b):
        for i in range(500):
            write(root, f"d{i % 7}/f{i}.txt", b"%d" % i)
    write(a, "d1/f1.txt", b"changed", mtime=1_700_000_100)  # modified
    write(b, "d1/f1.txt", b"1")
    (b / "d2/f2.txt").unlink()  # only in a
    write(b, "extra/new.bin", b"\x00")  # only in b
    os.symlink("d0/f0.txt", a / "link")
    os.symlink("d0/f7.txt", b / "link")  # symlink retargeted
    write(a, "same-meta.txt", b"aaaa")  # same size+mtime, different content
    write(b, "same-meta.txt", b"bbbb")
    return a, b


def test_diff(trees):
    a, b = trees
    res = setsync.diff(str(b), str(a))
    assert (res.local_files, res.remote_files) == (502, 502)
    assert res.modified == [b"d1/f1.txt", b"link"]
    assert res.remote_only == [b"d2/f2.txt"]
    assert res.local_only == [b"extra/new.bin"]
    assert res.bytes_sent + res.bytes_received < 502 * 16

    res = setsync.diff(str(b), str(a), checksum=True)
    assert res.modified == [b"d1/f1.txt", b"link", b"same-meta.txt"]


def test_identical(tmp_path):
    for root in ("a", "b"):
        for i in range(100):
            write(tmp_path / root, f"f{i}")
    res = setsync.diff(str(tmp_path / "a"), str(tmp_path / "b"))
    assert res.differences == 0 and res.round_trips == 1


def test_cli_pull(trees):
    a, b = trees
    out = subprocess.run(
        [sys.executable, os.path.join(DEMO, "setsync.py"), "diff", "-q", "--pull", "-0"]
        + [str(b), str(a)],
        capture_output=True,
        check=True,
    ).stdout
    assert out.split(b"\0")[:-1] == [b"d1/f1.txt", b"d2/f2.txt", b"link"]


def test_split_remote():
    assert setsync.split_remote("host:/data") == ("host", "/data")
    assert setsync.split_remote("user@host:") == ("user@host", ".")
    assert setsync.split_remote("./a:b") == (None, "./a:b")
    assert setsync.split_remote("/abs/path") == (None, "/abs/path")


def test_remote_over_fake_ssh(trees, tmp_path):
    # A stand-in for ssh: drop the host and run the command in a shell, as
    # sshd would. This exercises shipping the script as `python -c SOURCE`.
    fake = tmp_path / "fake-ssh"
    fake.write_text('#!/bin/sh\nshift\nexec sh -c "$*"\n')
    fake.chmod(0o755)
    a, b = trees
    res = setsync.diff(str(b), f"somehost:{a}", ssh=str(fake), remote_python=sys.executable)
    assert res.modified == [b"d1/f1.txt", b"link"]
    assert res.remote_only == [b"d2/f2.txt"]
