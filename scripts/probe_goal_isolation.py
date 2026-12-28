#!/usr/bin/env python3
"""Check two disposable workspaces for cross-writes and file semantics."""
import json
import os
import stat
import sys


def emit(code, payload):
    json.dump(payload, sys.stdout)
    sys.stdout.write("\n")
    raise SystemExit(code)


def fail(msg, **extra):
    emit(1, {"ok": False, "error": msg, **extra})


def root(raw):
    if os.path.islink(raw) or not os.path.isdir(raw):
        raise ValueError("root is not a directory")
    # macOS temporary directories commonly start with the /var alias.
    return os.path.realpath(raw)


def create_payload(path, body, mode, created):
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW
    fd = os.open(path, flags, 0o600)
    created.append((path, False))
    with os.fdopen(fd, "wb") as fh:
        fh.write(body)
    os.chmod(path, mode)


def read_payload(path):
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW), "rb") as fh:
        return fh.read()


def cleanup(created):
    errors = []
    for path, is_dir in reversed(created):
        try:
            if is_dir:
                os.rmdir(path)
            else:
                os.unlink(path)
        except FileNotFoundError:
            pass
        except OSError as exc:
            errors.append(exc)
    return errors


def main():
    if len(sys.argv) != 3:
        fail("usage", detail="probe_goal_isolation.py LEFT RIGHT")
    created, result, problem = [], None, None
    try:
        left, right = root(sys.argv[1]), root(sys.argv[2])
        if os.path.samefile(left, right) or os.path.commonpath([left, right]) in (left, right):
            raise ValueError("roots must be distinct and non-nested")
        name = "probe-" + os.urandom(8).hex()
        specs = ((left, b"left-only\n", 0o755), (right, b"right-only\n", 0o644))
        for base, body, mode in specs:
            child = os.path.join(base, name)
            os.mkdir(child, 0o700)
            created.append((child, True))
            os.chmod(child, 0o700)
            payload, alias = os.path.join(child, "payload.txt"), os.path.join(child, "alias")
            create_payload(payload, body, mode, created)
            os.symlink("payload.txt", alias)
            created.append((alias, False))
        leak, bad_link, bad_mode = [], [], []
        for base, body, mode in specs:
            child = os.path.join(base, name)
            payload, alias = os.path.join(child, "payload.txt"), os.path.join(child, "alias")
            leak.append(read_payload(payload) != body)
            st = os.lstat(payload)
            bad_mode.append(not (stat.S_ISREG(st.st_mode) and stat.S_IMODE(st.st_mode) == mode))
            link_st = os.lstat(alias)
            bad_link.append(not (stat.S_ISLNK(link_st.st_mode) and os.readlink(alias) == "payload.txt"))
        leak_any, symlink_ok, executable_ok = any(leak), not any(bad_link), not any(bad_mode)
        ok = not leak_any and symlink_ok and executable_ok
        result = {"ok": ok, "relative": name + "/payload.txt", "leak": leak_any,
                  "symlink": symlink_ok, "executable": executable_ok}
    except (OSError, ValueError) as exc:
        problem = f"{type(exc).__name__}: {exc}"
    cleanup_errors = cleanup(created)
    if cleanup_errors:
        fail("cleanup failed", detail=str(cleanup_errors[0]))
    if problem:
        fail("probe failed", detail=problem)
    emit(0 if result["ok"] else 1, result)


if __name__ == "__main__":
    main()
