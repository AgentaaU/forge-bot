"""Check Pi's user settings as the agent, without returning any file contents."""
import json
import os
import stat
import sys


def reject_constant(value):
    # Pi uses JSON.parse, which rejects NaN and Infinity.
    raise ValueError(value)


source = sys.argv[1]
path = os.path.join(os.environ["HOME"], ".pi", "agent", "settings.json")
fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK)
with os.fdopen(fd, "rb") as settings:
    if not stat.S_ISREG(os.fstat(fd).st_mode):
        sys.exit(1)
    limit = 1024 * 1024
    data = settings.read(limit + 1)
    if len(data) > limit:
        sys.exit(1)
    config = json.loads(data.decode("utf-8-sig"), parse_constant=reject_constant)

packages = config.get("packages") if isinstance(config, dict) else None
if not isinstance(packages, list):
    sys.exit(1)
for entry in packages:
    # Pi stores filtered packages as objects and ordinary packages as strings.
    if isinstance(entry, dict):
        entry = entry.get("source")
    if entry == source:
        sys.exit(0)
sys.exit(1)
