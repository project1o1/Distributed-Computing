import json
import os
import threading
import time
from queue import Queue

# F codes are faults, I codes are normal events
CODES = {
    "SERVER_READY": "I100",
    "JOB_ADDED": "I101",
    "JOB_DONE": "I102",
    "WORKER_ALIVE": "I110",
    "HEARTBEAT": "I111",
    "LEASE_GRANT": "I120",
    "RESULT_ACCEPTED": "I121",
    "LEASE_DONE": "I122",
    "SERVER_SPAWN": "I200",
    "LINK_UP": "I300",
    "WORKER_SUSPECT": "F110",
    "WORKER_DEAD": "F111",
    "MESSAGE_INVALID": "F113",
    "LEASE_EXPIRED": "F120",
    "LEASE_REVOKED": "F121",
    "RESULT_STALE": "F122",
    "RESULT_DUPLICATE": "F123",
    "RENDER_FAILED": "F124",
    "CHECKPOINT_INVALID": "F130",
    "CHECKPOINT_NONE_VALID": "F131",
    "CHECKPOINT_IO": "F132",
    "SERVER_STALL": "F140",
    "PACKAGE_FAILED": "F150",
    "SERVER_CRASH": "F200",
    "SERVER_HANG": "F201",
    "SAFE_MODE": "F202",
    "LINK_DOWN": "F300",
    "TASK_DROPPED": "F301",
}

class EventLog:
    def __init__(self, path, source):
        self.source = source
        self.fd = os.open(path, os.O_CREAT | os.O_APPEND | os.O_WRONLY, 0o644)
        # a busy disk can block a write for long, so it must not happen in the thread that logs
        self.lines = Queue()
        threading.Thread(target=self.write_lines, daemon=True).start()

    def write(self, name, **fields):
        event = {"t_ns": time.monotonic_ns(), "time": time.time(), "source": self.source, "code": CODES[name], "name": name}
        event.update(fields)
        self.lines.put((json.dumps(event) + "\n").encode('utf-8'))

    def write_lines(self):
        while True:
            # one write per line, so several processes can share the file
            try:
                os.write(self.fd, self.lines.get())
            except OSError as e:
                print(f"[ERROR] Failed to write event: {e}")
            self.lines.task_done()

    def flush(self):
        self.lines.join()
