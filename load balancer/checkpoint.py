import json
import os
import zlib

try:
    from fcntl import fcntl, F_FULLFSYNC
except ImportError:
    F_FULLFSYNC = None

def sync(path, full=False):
    # Windows cannot open a folder to sync it
    if os.name == "nt" and os.path.isdir(path):
        return
    fd = os.open(path, os.O_RDWR if os.name == "nt" else os.O_RDONLY)
    try:
        # on macOS a plain fsync leaves the data in the disk's own cache, and a full one empties that cache.
        # the full sync of a checkpoint therefore also covers the frames synced before it
        if full and F_FULLFSYNC is not None:
            fcntl(fd, F_FULLFSYNC)
        else:
            os.fsync(fd)
    finally:
        os.close(fd)

def encode(state):
    body = json.dumps(state).encode('utf-8')
    return f"{zlib.crc32(body):08x}\n".encode('utf-8') + body

def decode(data):
    crc, _, body = data.partition(b"\n")
    if crc != f"{zlib.crc32(body):08x}".encode('utf-8'):
        return None
    return json.loads(body)

class CheckpointStore:
    def __init__(self, folder):
        self.folder = folder
        self.paths = [f"{folder}/checkpoint.a", f"{folder}/checkpoint.b"]
        self.sequence = 0

    def load(self):
        # returns the newest valid state and the slots that are missing or damaged
        states = []
        missing = []
        invalid = []
        for path in self.paths:
            try:
                f = open(path, "rb")
            except FileNotFoundError:
                missing.append(path)
                continue
            data = f.read()
            f.close()
            state = decode(data)
            if state is None:
                invalid.append(path)
            else:
                states.append(state)
        newest = max(states, key=lambda state: state["sequence"], default=None)
        if newest is not None:
            self.sequence = newest["sequence"]
        return newest, missing, invalid

    def save(self, state):
        # always replaces the older slot, so the newest valid one survives a crash
        self.sequence += 1
        path = self.paths[self.sequence % 2]
        f = open(f"{path}.tmp", "wb")
        f.write(encode({**state, "sequence": self.sequence}))
        f.close()
        sync(f"{path}.tmp", full=True)
        os.replace(f"{path}.tmp", path)
        sync(self.folder)
