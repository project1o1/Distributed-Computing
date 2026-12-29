import os
import signal
import socket
import subprocess
import sys
import time
from constants import EXIT_NO_CHECKPOINT, HANG_TIMEOUT, MAX_RESTARTS, RESTART_WINDOW, START_TIMEOUT, TICK
from events import EventLog

class Supervisor:
    def __init__(self, server_args):
        self.server_args = server_args
        self.restarts = []
        self.resume = False
        self.server = None
        os.makedirs("server_blend_files", exist_ok=True)
        self.events = EventLog("server_blend_files/events.jsonl", "supervisor")

    def start(self):
        try:
            while True:
                exit_code = self.run_server()
                if exit_code == EXIT_NO_CHECKPOINT or not self.may_restart(time.monotonic()):
                    self.safe_mode()
        finally:
            if self.server is not None:
                self.server.kill()
                self.server.wait()

    def run_server(self):
        # a new socket for every server, so beats of the old one are never counted
        beats = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        beats.bind(("127.0.0.1", 0))
        beats.settimeout(TICK)
        app = os.path.join(os.path.dirname(os.path.abspath(__file__)), "app.py")
        command = [sys.executable, app, "--beat-port", str(beats.getsockname()[1])] + self.server_args
        if self.resume:
            command.append("--resume")
        self.server = subprocess.Popen(command)
        self.events.write("SERVER_SPAWN", pid=self.server.pid)
        print(f"[INFO] Server started with pid {self.server.pid}")
        try:
            return self.watch(beats)
        finally:
            beats.close()

    def watch(self, beats):
        # the server has been reaped when this returns, so two servers never run at once
        ready = False
        last_beat = last_tick = time.monotonic()
        while True:
            try:
                beat = beats.recv(1)
            except socket.timeout:
                beat = None
            now = time.monotonic()
            exit_code = self.server.poll()
            if exit_code is not None:
                self.events.write("SERVER_CRASH", exit_code=exit_code)
                print(f"[ERROR] Server exited with code {exit_code}")
                return exit_code

            # after a long pause of the supervisor itself the silence may be its own
            overslept = ready and now - last_tick > HANG_TIMEOUT / 2
            last_tick = now
            if beat or overslept:
                ready = self.resume = True
                last_beat = now
            if now - last_beat > (HANG_TIMEOUT if ready else START_TIMEOUT):
                self.server.kill()
                self.events.write("SERVER_HANG", silent_ms=round((now - last_beat) * 1000, 3))
                print(f"[ERROR] Server hung for {now - last_beat:.3f} seconds")
                return self.server.wait()

    def may_restart(self, now):
        self.restarts = [restart for restart in self.restarts if now - restart < RESTART_WINDOW]
        if len(self.restarts) == MAX_RESTARTS:
            return False
        self.restarts.append(now)
        return True

    def safe_mode(self):
        self.events.write("SAFE_MODE")
        print("[ERROR] Safe mode: the server stays down and the checkpoints are untouched. Restart the supervisor to continue")
        while True:
            time.sleep(1)

if __name__ == "__main__":
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    Supervisor(sys.argv[1:]).start()
