import argparse
import csv
import io
import json
import os
import random
import select
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import zipfile
from concurrent.futures import ProcessPoolExecutor

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
sys.path[:0] = [f"{ROOT}/client backend", f"{ROOT}/load balancer"]
from client import Client
from checkpoint import CheckpointStore

FRAMES = 120
WORKERS = 4
RUN_TIMEOUT = 30
OUTAGE = 0.7
HEARTBEAT_INTERVAL = 0.05
MISSED_HEARTBEATS = 3

WORKER_FAULTS = ["worker kill -9", "worker SIGSTOP (brief)", "worker SIGSTOP (long)", "network silence"]
SERVER_FAULTS = ["server kill -9", "server SIGSTOP", "corrupt checkpoint"]
FAULTS = ["no fault"] + WORKER_FAULTS + SERVER_FAULTS

class Commander(Client):
    def __init__(self, port, blend_file):
        super().__init__("127.0.0.1", port)
        self.type = "commander"
        self.results = None
        self.job = {
            "task_id": f"task-{self.ID}",
            "file_name": "balls.blend",
            "file": blend_file,
            "start_frame": 1,
            "end_frame": FRAMES,
            "fps": 24
        }

    def run(self):
        self.connect()
        self.send_message(self.job)
        while self.results is None:
            message = self.receive_message()
            if message is None:
                self.connect()
                self.send_message(self.job)
            elif "video" in message:
                self.results = bytes(message["file"])

class LateWorker(Client):
    # takes a new lease and then sends a wrong result for an old one
    def __init__(self, port):
        super().__init__("127.0.0.1", port)
        self.type = "worker"

    def greeting(self):
        return super().greeting() + [{"token": 0}]

    def receive_type(self, *message_types):
        while True:
            message = self.receive_message(RUN_TIMEOUT)
            if message is None or message.get("message_type") in message_types:
                return message

    def is_rejected(self, token, frame_num):
        self.connect()
        self.receive_type("task")
        self.send_message({"message_type": "frame", "token": token, "frame_num": frame_num, "frame": b"late", "fps": 24})
        reply = self.receive_type("ack", "reject")
        self.socket.close()
        return reply is not None and reply["message_type"] == "reject"

class Relay:
    # stands in front of one worker and, while held, forwards nothing but keeps every socket open
    def __init__(self, port):
        self.server_port = port
        self.open = threading.Event()
        self.open.set()
        self.listener = socket.create_server(("127.0.0.1", 0))
        self.port = self.listener.getsockname()[1]
        threading.Thread(target=self.accept, daemon=True).start()

    def accept(self):
        while True:
            worker_socket = self.listener.accept()[0]
            self.open.wait()
            try:
                server_socket = socket.create_connection(("127.0.0.1", self.server_port))
            except OSError:
                worker_socket.close()
                continue
            for pair in ((worker_socket, server_socket), (server_socket, worker_socket)):
                pair[0].setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                threading.Thread(target=self.forward, args=pair, daemon=True).start()

    def forward(self, source, target):
        try:
            while True:
                select.select([source], [], [])
                self.open.wait()
                data = source.recv(65536)
                if not data:
                    break
                target.sendall(data)
        except OSError:
            pass
        for s in (source, target):
            try:
                s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

class EventFile:
    def __init__(self, path):
        self.path = path
        self.offset = 0
        self.events = []

    def read(self):
        if os.path.exists(self.path):
            f = open(self.path, "rb")
            f.seek(self.offset)
            data = f.read()
            f.close()
            data = data[:data.rfind(b"\n") + 1]
            self.offset += len(data)
            self.events += [json.loads(line) for line in data.splitlines()]
        return self.events

    def wait(self, find):
        deadline = time.monotonic() + RUN_TIMEOUT
        while time.monotonic() < deadline:
            found = find(self.read())
            if found:
                return found
            time.sleep(0.002)
        raise TimeoutError(f"nothing found in {self.path}")

    def count(self, name, **fields):
        return len(select_events(self.events, name, **fields))

def select_events(events, name, since=0, **fields):
    return [e for e in events if e["name"] == name and e["t_ns"] >= since and all(e.get(k) == v for k, v in fields.items())]

class Run:
    def __init__(self, folder, seed, fault, grace_period, log_heartbeats=False):
        self.folder = folder
        self.seed = seed
        self.fault = fault
        self.grace_period = grace_period
        self.random = random.Random(seed)
        self.processes = []
        self.relay = None
        self.notes = []
        self.target_id = None
        for name in ("server", "worker", "bin"):
            os.makedirs(f"{folder}/{name}")
        # the fake frames are not real images, so the video step is a stub
        f = open(f"{folder}/bin/ffmpeg", "w")
        f.write("#!/bin/sh\necho video > results.mp4\n")
        f.close()
        os.chmod(f"{folder}/bin/ffmpeg", 0o755)

        self.port = self.free_port()
        self.server_events = EventFile(f"{folder}/server/server_blend_files/events.jsonl")
        self.worker_events = EventFile(f"{folder}/worker/worker_blend_files/events.jsonl")
        self.blend_file = f"blend file {seed}".encode('utf-8')
        self.commander = Commander(self.port, self.blend_file)
        self.late_worker = LateWorker(self.port)
        self.server_args = ["--port", str(self.port), "--frames-per-task", "1", "--grace-period", str(grace_period)]
        if log_heartbeats:
            self.server_args.append("--log-heartbeats")

    def free_port(self):
        # below the ephemeral range, where no outgoing connection can take it during a restart
        port = 20000 + self.seed % 10000
        while True:
            try:
                socket.create_server(("127.0.0.1", port)).close()
                return port
            except OSError:
                port += 1

    def spawn(self, script, args, folder):
        env = {**os.environ, "PATH": f"{self.folder}/bin:{os.environ['PATH']}"}
        output = open(f"{self.folder}/output.log", "ab")
        process = subprocess.Popen([sys.executable, f"{ROOT}/{script}"] + args, cwd=f"{self.folder}/{folder}", env=env,
                                   stdin=subprocess.DEVNULL, stdout=output, stderr=output)
        output.close()
        self.processes.append(process)
        return process

    def execute(self):
        try:
            return self.measure()
        except TimeoutError as e:
            self.notes.append(str(e))
            return self.outcome(None, None, None)
        finally:
            for process in self.processes[1:]:
                process.kill()
            # SIGTERM lets the supervisor stop its server too
            self.processes[0].terminate()
            for process in self.processes:
                process.wait()

    def measure(self):
        self.supervisor = self.spawn("load balancer/supervisor.py", self.server_args, "server")
        self.server_events.wait(lambda events: select_events(events, "SERVER_READY"))
        for i in range(WORKERS):
            port = self.port
            if i == 0 and self.fault == "network silence":
                self.relay = Relay(self.port)
                port = self.relay.port
            self.spawn("worker/app.py", ["--port", str(port), "--blender", f"{HERE}/fake_blender.sh"], "worker")
        target_pid = self.processes[1].pid
        self.worker_events.wait(lambda events: len(select_events(events, "LINK_UP")) == WORKERS)
        self.target_id = select_events(self.worker_events.events, "LINK_UP", pid=target_pid)[0]["source"]

        commander_thread = threading.Thread(target=self.commander.run, daemon=True)
        commander_thread.start()
        start = lifted = None
        if self.fault != "no fault":
            start, lifted = self.inject(target_pid)
            if self.fault == "worker kill -9" or self.fault in SERVER_FAULTS:
                self.send_late_result(start)
        commander_thread.join(RUN_TIMEOUT)
        if self.fault in ("worker SIGSTOP (long)", "network silence"):
            self.server_events.wait(lambda events: select_events(events, "WORKER_ALIVE", since=lifted, worker_id=self.target_id))
        self.server_events.read()
        return self.outcome(start, lifted, self.commander.results)

    def inject(self, target_pid):
        # somewhere between 10% and 30% of the job, and for worker faults while the worker holds a lease
        after = FRAMES * self.random.randint(10, 30) // 100
        self.server_events.wait(lambda events: len(select_events(events, "RESULT_ACCEPTED")) >= after)
        if self.fault in WORKER_FAULTS:
            now = time.monotonic_ns()
            self.server_events.wait(lambda events: select_events(events, "LEASE_GRANT", since=now, worker_id=self.target_id))
        time.sleep(self.random.uniform(0, 0.02))
        server_pid = select_events(self.server_events.read(), "SERVER_SPAWN")[-1]["pid"]

        start = time.monotonic_ns()
        if self.fault == "worker kill -9":
            os.kill(target_pid, signal.SIGKILL)
        elif self.fault.startswith("worker SIGSTOP"):
            os.kill(target_pid, signal.SIGSTOP)
            brief = MISSED_HEARTBEATS * HEARTBEAT_INTERVAL + self.grace_period / 4
            time.sleep(brief if "brief" in self.fault else OUTAGE)
            os.kill(target_pid, signal.SIGCONT)
        elif self.fault == "network silence":
            self.relay.open.clear()
            time.sleep(OUTAGE)
            self.relay.open.set()
        elif self.fault == "server kill -9":
            os.kill(server_pid, signal.SIGKILL)
        elif self.fault == "server SIGSTOP":
            os.kill(server_pid, signal.SIGSTOP)
        elif self.fault == "corrupt checkpoint":
            # stopped first, so the damaged slot is still the newest one when the server dies
            os.kill(server_pid, signal.SIGSTOP)
            self.damage_newest_checkpoint()
            start = time.monotonic_ns()
            os.kill(server_pid, signal.SIGKILL)
        return start, time.monotonic_ns()

    def send_late_result(self, start):
        # waits until the recovery is over, so this cannot change its measured time
        self.server_events.wait(lambda events: self.get_times(events, start, None)[1])
        old = [e for e in select_events(self.server_events.events, "LEASE_GRANT") if e["t_ns"] < start][-1]
        if not self.late_worker.is_rejected(old["token"], old["start_frame"]):
            self.notes.append("late result not rejected")

    def damage_newest_checkpoint(self):
        store = CheckpointStore(f"{self.folder}/server/server_blend_files")
        store.load()
        path = store.paths[store.sequence % 2]
        f = open(path, "rb")
        data = bytearray(f.read())
        f.close()
        kind = self.seed % 3
        if kind == 0:
            data[self.random.randrange(len(data))] ^= 1 << self.random.randrange(8)
        elif kind == 1:
            data = data[:len(data) // 2]
        else:
            data = bytes(len(data))
        f = open(path, "wb")
        f.write(data)
        f.close()

    def outcome(self, start, lifted, results):
        events = self.server_events.events
        detected = recovered = None
        if start is not None:
            detected, recovered = self.get_times(events, start, lifted)
        result = {
            "fault": self.fault,
            "completed": results is not None,
            "detection_ms": detected,
            "recovery_ms": recovered,
            "duplicates": 0,
            "lost": FRAMES,
            "wrong": 0,
            "stale": self.server_events.count("RESULT_STALE"),
            "resent": self.server_events.count("RESULT_DUPLICATE"),
            "restarts": self.server_events.count("SERVER_SPAWN") - 1,
            "leases": self.server_events.count("LEASE_GRANT"),
            "fencing_violations": count_fencing_violations(events)
        }
        if results is not None:
            self.check_results(results, result)
        self.check_behaviour(result)
        result["notes"] = "; ".join(self.notes)
        return result

    def check_results(self, results, result):
        # compares the zip the commander got with frames computed here
        archive = zipfile.ZipFile(io.BytesIO(results))
        images = {name: archive.read(name).decode('utf-8') for name in archive.namelist() if name.endswith(".png")}
        expected = {f"results/{i}.png": f"{self.blend_file.decode('utf-8')} {i}\n" for i in range(1, FRAMES + 1)}
        result["lost"] = len(expected.keys() - images.keys())
        result["wrong"] = sum(images[name] != expected.get(name) for name in images)
        # the server adds 1 to received for every result it counts, so any excess is a frame counted twice
        state = CheckpointStore(f"{self.folder}/server/server_blend_files").load()[0]
        job = state["jobs"][self.commander.ID]
        result["duplicates"] = job["received"] - len(set(job["completed"]))

    def get_times(self, events, start, lifted):
        def first(name, since=start, **fields):
            return next((e["t_ns"] for e in select_events(events, name, since=since, **fields)), None)

        names = {"server kill -9": "SERVER_CRASH", "server SIGSTOP": "SERVER_HANG", "corrupt checkpoint": "CHECKPOINT_INVALID"}
        if self.fault in names:
            detected = first(names[self.fault])
            recovered = first("LEASE_GRANT", since=detected) if detected else None
        else:
            detected = first("WORKER_SUSPECT", worker_id=self.target_id)
            if "brief" in self.fault:
                start_of_recovery = lifted
                recovered = first("WORKER_ALIVE", since=lifted, worker_id=self.target_id)
                return to_ms(detected, start), to_ms(recovered, start_of_recovery)
            recovered = None
            revoked = select_events(events, "LEASE_REVOKED", since=start, worker_id=self.target_id)
            if revoked:
                grant = select_events(events, "LEASE_GRANT", token=revoked[0]["token"])[0]
                recovered = first("LEASE_GRANT", since=revoked[0]["t_ns"], start_frame=grant["start_frame"])
        return to_ms(detected, start), to_ms(recovered, start)

    def check_behaviour(self, result):
        count = self.server_events.count
        target = {"worker_id": self.target_id}
        expected = {
            "unexpected restart count": result["restarts"] == (self.fault in SERVER_FAULTS),
            "detection or recovery not measured": self.fault == "no fault" or None not in (result["detection_ms"], result["recovery_ms"]),
            "wrong results": result["duplicates"] == result["lost"] == result["wrong"] == 0,
            "fencing violation": result["fencing_violations"] == 0,
            "lease expired": count("LEASE_EXPIRED") == 0,
            "server stalled": count("SERVER_STALL") == 0,
            "invalid message": count("MESSAGE_INVALID") == 0,
            "render failed": count("RENDER_FAILED") == 0
        }
        if self.fault not in SERVER_FAULTS:
            healthy = count("WORKER_SUSPECT") - count("WORKER_SUSPECT", worker_id=self.late_worker.ID)
            if self.fault != "no fault":
                healthy -= count("WORKER_SUSPECT", **target)
            expected["healthy worker suspected"] = healthy == 0
        if self.fault == "worker SIGSTOP (brief)":
            expected["slow worker declared dead"] = count("WORKER_DEAD") == 0
        elif self.fault in WORKER_FAULTS:
            expected["worker not declared dead once"] = count("WORKER_DEAD", **target) == 1
        elif self.fault == "corrupt checkpoint":
            expected["damaged slot not found once"] = count("CHECKPOINT_INVALID") == 1
        self.notes += [note for note, ok in expected.items() if not ok]

def to_ms(end, start):
    return None if end is None else (end - start) / 1e6

def count_fencing_violations(events):
    # every token must be larger than all earlier ones, and only the open lease may have its result accepted
    open_tokens = set()
    newest = violations = 0
    for event in events:
        name = event["name"]
        if name == "SERVER_READY":
            open_tokens.clear()
        elif name == "LEASE_GRANT":
            violations += event["token"] <= newest
            newest = max(newest, event["token"])
            open_tokens.add(event["token"])
        elif name in ("LEASE_REVOKED", "LEASE_DONE"):
            open_tokens.discard(event["token"])
        elif name == "RESULT_ACCEPTED":
            violations += event["token"] not in open_tokens
    return violations

def execute(folder, seed, fault, grace_period, log_heartbeats=False):
    run = Run(folder, seed, fault, grace_period, log_heartbeats)
    result = run.execute()
    late = [e["late_ms"] for e in run.server_events.events if e["name"] == "HEARTBEAT"]
    if result["completed"] and not result["notes"]:
        shutil.rmtree(folder)
    return result, late

def percentile(values, p):
    # nearest rank
    values = sorted(values)
    return values[max(0, -(-len(values) * p // 100) - 1)]

def spread(values):
    values = [value for value in values if value is not None]
    if not values:
        return "n/a"
    return " / ".join(f"{percentile(values, p):.1f}" for p in (50, 95, 100))

def summarize(results):
    lines = [
        "| fault | detection p50 / p95 / max (ms) | recovery p50 / p95 / max (ms) | duplicates | lost | wrong | stale rejected | completed | as designed |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|"
    ]
    for fault in FAULTS:
        rows = [result for result in results if result["fault"] == fault]
        if not rows:
            continue
        total = lambda key: sum(row[key] for row in rows)
        designed = sum(row["completed"] and not row["notes"] for row in rows)
        lines.append(f"| {fault} | {spread([r['detection_ms'] for r in rows])} | {spread([r['recovery_ms'] for r in rows])} "
                     f"| {total('duplicates')} | {total('lost')} | {total('wrong')} | {total('stale')} "
                     f"| {total('completed')}/{len(rows)} | {designed}/{len(rows)} |")
    return "\n".join(lines)

def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--runs", type=int, default=30)
    parser.add_argument("--calibration-runs", type=int, default=12)
    parser.add_argument("--jobs", type=int, default=4, help="runs in flight at once")
    parser.add_argument("--faults", nargs="+", choices=FAULTS, default=FAULTS)
    parser.add_argument("--out", default=f"{HERE}/results")
    args = parser.parse_args()
    folder = tempfile.mkdtemp(prefix="campaign-")

    with ProcessPoolExecutor(args.jobs) as pool:
        # the same load as the fault runs, so the grace period fits it
        futures = [pool.submit(execute, f"{folder}/calibration-{i}", 9000 + i, "no fault", 1.0, True) for i in range(args.calibration_runs)]
        late = [value for future in futures for value in future.result()[1]]
        grace_period = round(HEARTBEAT_INTERVAL + 4 * max(late) / 1000, 3)
        calibration = (f"Heartbeat jitter over {len(late)} heartbeats: p50 {percentile(late, 50):.2f} ms, p99 {percentile(late, 99):.2f} ms, "
                       f"max {max(late):.2f} ms. Grace period: {grace_period * 1000:.0f} ms.")
        print(calibration)

        # the faults take turns, so a slow moment of the machine does not land on one of them
        futures = []
        for i in range(args.runs):
            for fault in args.faults:
                seed = FAULTS.index(fault) * 1000 + i
                futures.append(pool.submit(execute, f"{folder}/{seed}", seed, fault, grace_period))
        results = [future.result()[0] for future in futures]

    os.makedirs(args.out, exist_ok=True)
    f = open(f"{args.out}/campaign.csv", "w", newline="")
    writer = csv.DictWriter(f, results[0].keys(), lineterminator="\n")
    writer.writeheader()
    writer.writerows(results)
    f.close()
    leases = sum(result["leases"] for result in results)
    violations = sum(result["fencing_violations"] for result in results)
    summary = f"{calibration}\n\n{summarize(results)}\n\n{leases} leases granted, {violations} fencing violations.\n"
    f = open(f"{args.out}/summary.md", "w")
    f.write(summary)
    f.close()
    print(summary)

    failed = [result for result in results if not result["completed"] or result["notes"] or result["duplicates"] or result["lost"] or result["wrong"]]
    for result in failed:
        print(result)
    if failed:
        print(f"The logs of these runs are in {folder}")
    else:
        shutil.rmtree(folder, ignore_errors=True)
    sys.exit(1 if failed else 0)

if __name__ == "__main__":
    main()
