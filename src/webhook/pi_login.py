"""Run as the agent account. Never print credentials or file contents."""
import json
import math
import os
import secrets
import stat
import sys


def valid_credential(entry):
    """Match Pi 1.10's ReadOnlyAuthStorage.load without resolving secrets."""
    if not isinstance(entry, dict):
        return False
    if entry.get("type") == "api_key":
        env = entry.get("env", {})
        return (
            isinstance(entry.get("key", ""), str)
            and isinstance(env, dict)
            and all(isinstance(value, str) for value in env.values())
        )
    if entry.get("type") == "oauth":
        expires = entry.get("expires")
        return (
            isinstance(entry.get("access"), str)
            and isinstance(entry.get("refresh"), str)
            and type(expires) in (int, float)  # JSON booleans are not numbers.
            and math.isfinite(expires)
        )
    return False


credential = json.load(sys.stdin)
os.umask(0o077)
# Pin each directory before descending, without following symlinks.
for path in (os.environ["HOME"], ".pi", "agent"):
    if not os.path.isabs(path):
        try:
            os.mkdir(path, 0o700)
        except FileExistsError:
            pass
    directory = os.open(path, os.O_DIRECTORY | os.O_NOFOLLOW)
    os.fchdir(directory)
    os.close(directory)

# Cooperate with Pi's proper-lockfile writer. A busy or invalid store is a
# per-account failure, never a reason to discard existing credentials.
os.mkdir("auth.json.lock")
try:
    try:
        fd = os.open("auth.json", os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except FileNotFoundError:
        auth = {}
    else:
        with os.fdopen(fd, encoding="utf-8-sig") as current:
            info = os.fstat(fd)
            if not stat.S_ISREG(info.st_mode) or info.st_size > 1024 * 1024:
                sys.exit(1)
            auth = json.load(current)
    if not isinstance(auth, dict):
        sys.exit(1)
    auth["openai"] = credential
    # Pi rejects the whole store if any retained provider is invalid.
    if not all(valid_credential(entry) for entry in auth.values()):
        sys.exit(1)
    temp = ".auth-" + secrets.token_hex(16)
    fd = os.open(temp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as output:
            json.dump(auth, output, indent=2, allow_nan=False)
            output.write("\n")
            output.flush()
            os.fsync(output.fileno())
        os.replace(temp, "auth.json")
    except BaseException:
        os.unlink(temp)
        raise
finally:
    os.rmdir("auth.json.lock")
