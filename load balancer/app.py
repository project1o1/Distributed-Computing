# server.py
import argparse
import json
import os
import shutil
import socket
import subprocess
import threading
import time
from collections import deque
from queue import Queue
import nanoid
from checkpoint import CheckpointStore, sync
from constants import (
    ACKNOWLEDGEMENT_SIZE, BEAT_INTERVAL, CHECKPOINT_INTERVAL, DATA_SIZE_PER_PACKET, EXIT_NO_CHECKPOINT, GRACE_PERIOD,
    HANDSHAKE_TIMEOUT, HEADER_SIZE, HEARTBEAT_INTERVAL, LEASE_TIMEOUT, PORT, TICK
)
from events import EventLog
from health import WorkerHealth

class Server:
    def __init__(self, IP, port, resume=False, grace_period=GRACE_PERIOD, frames_per_task=0, beat_port=0, log_heartbeats=False):
        self.IP = IP
        self.PORT = port
        self.resume = resume
        self.grace_period = grace_period
        self.frames_per_task = frames_per_task
        self.beat_address = ("127.0.0.1", beat_port)
        self.log_heartbeats = log_heartbeats

        self.workers = {}
        self.worker_health = {}
        self.commanders = {}
        self.commander_status = {}

        # messages waiting for each client, sent by its own thread so a frozen client blocks nobody else
        self.outboxes = {}

        self.jobs = {}
        self.adding_jobs = set()
        self.all_messages = {}
        self.assigned_tasks = {}
        self.result_queue = Queue()

        # a fencing token is the epoch in the high bits and a counter in the low bits
        self.epoch = 0
        self.token_counter = 0

        # version counts the changes to jobs, unsynced_paths are the files the next checkpoint relies on
        self.version = 0
        self.unsynced_paths = []

        # the lock guards everything above, changed is notified whenever version, commander_status or adding_jobs changes
        self.lock = threading.Lock()
        self.changed = threading.Condition(self.lock)

        # frames are moved into the results one at a time, without keeping the lock during the disk access
        self.results_lock = threading.Lock()

        # the port is also the lock on the checkpoints, so take it before reading them
        self.server_socket = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        if os.name != "nt":
            self.server_socket.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.server_socket.bind((self.IP, self.PORT))
        self.server_socket.listen()

        os.makedirs("server_blend_files", exist_ok=True)
        self.events = EventLog("server_blend_files/events.jsonl", "server")
        self.checkpoints = CheckpointStore("server_blend_files")

    def start(self):
        self.recover()
        print(f"[INFO] Server listening on {self.IP}:{self.PORT}")
        for target in (self.save_checkpoints, self.handle_result_queue, self.monitor_workers):
            threading.Thread(target=target, daemon=True).start()

        while True:
            client_socket, client_address = self.server_socket.accept()
            threading.Thread(target=self.handle_client, args=(client_socket, client_address), daemon=True).start()

    def recover(self):
        state, missing, invalid = self.checkpoints.load()
        first_start = not self.resume and len(missing) == 2
        if not first_start:
            for path in missing + invalid:
                self.events.write("CHECKPOINT_INVALID", path=path)
                print(f"[ERROR] Checkpoint {path} is missing or damaged")
        if state is None:
            if not first_start:
                self.events.write("CHECKPOINT_NONE_VALID")
                print("[ERROR] No valid checkpoint is left")
                self.events.flush()
                raise SystemExit(EXIT_NO_CHECKPOINT)
            state = {"epoch": 0, "jobs": {}}

        self.epoch = state["epoch"] + 1
        for commander_id, job in state["jobs"].items():
            folder = f"server_blend_files/{commander_id}"
            # without its file the job cannot continue, the commander sends it again when it reconnects
            if not os.path.exists(f"{folder}/{job['file_name']}"):
                print(f"[ERROR] The file of commander {commander_id} is missing")
                continue
            os.makedirs(f"{folder}/results", exist_ok=True)
            completed = {frame_num for frame_num in job["completed"] if os.path.exists(f"{folder}/results/{frame_num}.png")}
            job["received"] -= len(job["completed"]) - len(completed)
            job["completed"] = completed
            self.jobs[commander_id] = job
            self.commander_status[commander_id] = "idle" if self.is_complete(job) else "busy"
            self.add_messages(commander_id, job["start_frame"], job["end_frame"])
        # both slots get the new epoch before any token does, so losing one cannot bring an old epoch back
        self.checkpoints.save(self.get_state())
        self.checkpoints.save(self.get_state())
        self.events.write("SERVER_READY", epoch=self.epoch, jobs=len(self.jobs))

    def get_state(self):
        jobs = {commander_id: {**job, "completed": sorted(job["completed"])} for commander_id, job in self.jobs.items()}
        return {"epoch": self.epoch, "jobs": jobs}

    def is_complete(self, job):
        return len(job["completed"]) == job["end_frame"] - job["start_frame"] + 1

    def save_checkpoints(self):
        saved = 0
        while True:
            with self.lock:
                while self.version == saved:
                    self.changed.wait()
                saved = self.version
                state = self.get_state()
                paths, self.unsynced_paths = self.unsynced_paths, []
            try:
                for path in dict.fromkeys(paths):
                    sync(path)
                self.checkpoints.save(state)
            except OSError as e:
                # the supervisor restarts the server from the last good checkpoint
                self.events.write("CHECKPOINT_IO", error=str(e))
                print(f"[ERROR] Failed to save checkpoint: {e}")
                self.events.flush()
                os._exit(1)

            for commander_id, job in state["jobs"].items():
                if self.is_complete(job) and self.commander_status[commander_id] == "busy":
                    self.events.write("JOB_DONE", commander_id=commander_id, received=job["received"])
                    with self.lock:
                        self.commander_status[commander_id] = "idle"
                        self.changed.notify_all()
                    self.result_queue.put(commander_id)
            time.sleep(CHECKPOINT_INTERVAL)

    def monitor_workers(self):
        beats = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        next_beat = 0
        last_tick = time.monotonic()
        while True:
            time.sleep(TICK)
            with self.lock:
                now = time.monotonic()
                gap = now - last_tick
                last_tick = now
                if gap > HEARTBEAT_INTERVAL:
                    self.events.write("SERVER_STALL", gap_ms=round(gap * 1000, 3))
                    for health in self.worker_health.values():
                        health.excuse(gap, now)
                self.check_workers(now)
                self.check_leases(now)
                self.assign_tasks(now)
            if self.beat_address[1] and now >= next_beat:
                next_beat = now + BEAT_INTERVAL
                beats.sendto(b".", self.beat_address)

    def check_workers(self, now):
        for worker_id, health in list(self.worker_health.items()):
            status = health.check(now)
            if status == "suspect":
                self.events.write("WORKER_SUSPECT", worker_id=worker_id, reason="silent")
                print(f"[INFO] Worker {worker_id} is silent")
            elif status == "dead":
                self.events.write("WORKER_DEAD", worker_id=worker_id)
                print(f"[INFO] Worker {worker_id} is dead")
                self.revoke_task(worker_id, "WORKER_DEAD")
                self.close_client(self.workers.pop(worker_id)[0], self.outboxes.pop(worker_id))
                del self.worker_health[worker_id]

    def check_leases(self, now):
        for worker_id, lease in list(self.assigned_tasks.items()):
            if now > lease["deadline"]:
                self.events.write("LEASE_EXPIRED", worker_id=worker_id, token=lease["token"])
                self.revoke_task(worker_id, "LEASE_EXPIRED")

    def assign_tasks(self, now):
        for worker_id, health in self.worker_health.items():
            if health.status != "alive" or worker_id in self.assigned_tasks:
                continue
            message = self.next_message()
            if message is None:
                return
            self.token_counter += 1
            token = self.epoch << 32 | self.token_counter
            message["token"] = token
            self.assigned_tasks[worker_id] = {"token": token, "message": message, "deadline": now + LEASE_TIMEOUT}
            self.events.write("LEASE_GRANT", worker_id=worker_id, token=token, commander_id=message["commander_id"],
                              start_frame=message["message"]["start_frame"], end_frame=message["message"]["end_frame"])
            self.outboxes[worker_id].put(message)

    def revoke_task(self, worker_id, reason):
        lease = self.assigned_tasks.pop(worker_id, None)
        if lease is None:
            return
        self.events.write("LEASE_REVOKED", worker_id=worker_id, token=lease["token"], reason=reason)
        self.reject_token(worker_id, lease["token"])
        task = lease["message"]["message"]
        # interrupted frames go to the front, frames that failed to render go to the back
        self.add_messages(lease["message"]["commander_id"], task["start_frame"], task["end_frame"], first=reason != "RENDER_FAILED")

    def reject_token(self, worker_id, token):
        self.outboxes[worker_id].put({"message_type": "reject", "token": token})

    def handle_client(self, client_socket, client_address):
        try:
            client_socket.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            client_socket.settimeout(HANDSHAKE_TIMEOUT)
            client_type = self.receive_message(client_socket)
            client_id = self.receive_message(client_socket)
            if client_type == "worker" and client_id is not None:
                held = self.receive_message(client_socket)
                if held is not None:
                    client_socket.settimeout(None)
                    self.handle_worker(client_socket, client_address, client_id, held["token"])
            elif client_type == "commander" and client_id is not None:
                client_socket.settimeout(None)
                self.handle_commander(client_socket, client_address, client_id)
        finally:
            client_socket.close()

    def close_client(self, client_socket, outbox):
        outbox.put(None)
        try:
            client_socket.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass

    def handle_send(self, client_socket, outbox):
        while True:
            message = outbox.get()
            if message is None:
                break
            if message.get("message_type") == "task":
                message = self.add_file(message)
            if not self.send_message(message, client_socket):
                break

    def add_file(self, message):
        task = message["message"]
        f = open(f"server_blend_files/{message['commander_id']}/{task['file_name']}", "rb")
        file = f.read()
        f.close()
        return {**message, "file": file}

    def handle_worker(self, worker_socket, worker_address, worker_id, held_token):
        outbox = Queue()
        with self.lock:
            if worker_id in self.workers:
                self.close_client(self.workers[worker_id][0], self.outboxes[worker_id])
            self.workers[worker_id] = (worker_socket, worker_address)
            self.worker_health[worker_id] = WorkerHealth(time.monotonic(), self.grace_period)
            self.outboxes[worker_id] = outbox
            self.events.write("WORKER_ALIVE", worker_id=worker_id, reason="connected")
            print(f"[INFO] Worker {worker_id} connected to server")
            # a worker that reconnects in time keeps its lease
            lease = self.assigned_tasks.get(worker_id)
            if lease is not None and lease["token"] != held_token:
                self.revoke_task(worker_id, "NOT_HELD")
            if held_token and (lease is None or lease["token"] != held_token):
                self.reject_token(worker_id, held_token)

        threading.Thread(target=self.handle_send, args=(worker_socket, outbox), daemon=True).start()
        self.handle_worker_receive(worker_socket, worker_id, outbox)

        with self.lock:
            if self.is_current(worker_id, worker_socket):
                if self.worker_health[worker_id].suspect(time.monotonic()):
                    self.events.write("WORKER_SUSPECT", worker_id=worker_id, reason="disconnected")
                    print(f"[INFO] Worker {worker_id} disconnected from server")
        self.close_client(worker_socket, outbox)

    def is_current(self, worker_id, worker_socket):
        return worker_id in self.workers and self.workers[worker_id][0] is worker_socket

    def handle_worker_receive(self, worker_socket, worker_id, outbox):
        last_heartbeat = None
        while True:
            message = self.receive_message(worker_socket, lambda: self.worker_heard(worker_id, worker_socket))
            if message is None:
                break
            message_type = message["message_type"]
            if message_type == "heartbeat":
                now = time.monotonic()
                if self.log_heartbeats and last_heartbeat is not None:
                    late = max(0, now - last_heartbeat - HEARTBEAT_INTERVAL)
                    self.events.write("HEARTBEAT", worker_id=worker_id, late_ms=round(late * 1000, 3))
                last_heartbeat = now
                outbox.put({"message_type": "heartbeat"})
            elif message_type == "frame":
                status = self.handle_frame(worker_id, message)
                reply = "reject" if status == "stale" else "ack"
                outbox.put({"message_type": reply, "token": message["token"], "frame_num": message["frame_num"]})
            elif message_type == "failed":
                with self.lock:
                    lease = self.assigned_tasks.get(worker_id)
                    if lease is not None and lease["token"] == message["token"]:
                        self.events.write("RENDER_FAILED", worker_id=worker_id, token=message["token"])
                        print(f"[ERROR] Worker {worker_id} failed to render its frames")
                        self.revoke_task(worker_id, "RENDER_FAILED")

    def worker_heard(self, worker_id, worker_socket):
        # any data counts, a large frame can take longer than a heartbeat interval to arrive
        with self.lock:
            if self.is_current(worker_id, worker_socket) and self.worker_health[worker_id].heard(time.monotonic()):
                self.events.write("WORKER_ALIVE", worker_id=worker_id, reason="heard")
                print(f"[INFO] Worker {worker_id} is back")

    def check_frame(self, worker_id, token, frame_num):
        lease = self.assigned_tasks.get(worker_id)
        if lease is None or lease["token"] != token:
            return "stale"
        task = lease["message"]["message"]
        if not task["start_frame"] <= frame_num <= task["end_frame"]:
            return "stale"
        if frame_num in self.jobs[lease["message"]["commander_id"]]["completed"]:
            return "duplicate"
        return "accepted"

    def handle_frame(self, worker_id, message):
        token = message["token"]
        frame_num = message["frame_num"]
        with self.lock:
            status = self.check_frame(worker_id, token, frame_num)
            if status != "accepted":
                self.events.write(f"RESULT_{status.upper()}", worker_id=worker_id, token=token, frame_num=frame_num)
                return status
            commander_id = self.assigned_tasks[worker_id]["message"]["commander_id"]

        folder = f"server_blend_files/{commander_id}"
        path = f"{folder}/results/{frame_num}.png"
        temp_path = f"{folder}/{frame_num}.{token}.tmp"
        f = open(temp_path, "wb")
        f.write(message["frame"])
        f.close()

        with self.results_lock:
            with self.lock:
                status = self.check_frame(worker_id, token, frame_num)
            if status == "accepted":
                os.replace(temp_path, path)
            else:
                os.remove(temp_path)
            with self.lock:
                # the lease may have ended since the last check, then the next lease overwrites the frame
                if status == "accepted":
                    status = self.check_frame(worker_id, token, frame_num)
                self.events.write(f"RESULT_{status.upper()}", worker_id=worker_id, token=token, frame_num=frame_num)
                if status == "accepted":
                    self.unsynced_paths += [path, f"{folder}/results"]
                    self.count_frame(worker_id, commander_id, frame_num)
        return status

    def count_frame(self, worker_id, commander_id, frame_num):
        job = self.jobs[commander_id]
        job["completed"].add(frame_num)
        job["received"] += 1
        self.version += 1
        self.changed.notify_all()
        print(f"[INFO] {len(job['completed'])} / {job['end_frame'] - job['start_frame'] + 1} frames received for commander {commander_id}", end="\r")
        self.send_progress(commander_id)

        lease = self.assigned_tasks[worker_id]
        lease["deadline"] = time.monotonic() + LEASE_TIMEOUT
        task = lease["message"]["message"]
        if job["completed"].issuperset(range(task["start_frame"], task["end_frame"] + 1)):
            self.events.write("LEASE_DONE", worker_id=worker_id, token=lease["token"])
            del self.assigned_tasks[worker_id]

    def send_progress(self, commander_id):
        if commander_id in self.outboxes:
            self.outboxes[commander_id].put({"message": "frame_rendered", "rendered": len(self.jobs[commander_id]["completed"])})

    def handle_result_queue(self):
        while True:
            commander_id = self.result_queue.get()
            with self.lock:
                job = self.jobs.get(commander_id)
                outbox = self.outboxes.get(commander_id)
            # without a commander the results wait on disk until it reconnects
            if job is None or outbox is None:
                continue
            outbox.put({"message": "rendered"})
            print(f"[INFO] All results are Rendered for commander {commander_id}")
            try:
                outbox.put(self.package_results(commander_id, job["fps"]))
                print(f"[INFO] Results sent to commander {commander_id}")
            except OSError as e:
                self.events.write("PACKAGE_FAILED", commander_id=commander_id, error=str(e))
                print(f"[ERROR] Failed to package results for commander {commander_id}: {e}")
                outbox.put({"message": "failed"})

    def package_results(self, commander_id, fps):
        folder = f"server_blend_files/{commander_id}"
        for file_name in ("results.zip", "results.mp4"):
            if os.path.exists(f"{folder}/{file_name}"):
                os.remove(f"{folder}/{file_name}")
        # zip only the results folder
        subprocess.run(["zip", "-q", "-r", "results.zip", "./results"], cwd=folder)
        subprocess.run(["ffmpeg", "-r", str(fps), "-i", "results/%d.png", "-c:v", "libx264", "-vf", f"fps={fps}", "-y", "results.mp4"],
                       cwd=folder, stdin=subprocess.DEVNULL)

        # send the zip file
        f = open(f"{folder}/results.zip", "rb")
        file = f.read()
        f.close()

        f = open(f"{folder}/results.mp4", "rb")
        file_mp4 = f.read()
        f.close()

        return {
            "file_name": "results.zip",
            "file": file,
            "video_name": "results.mp4",
            "video": file_mp4
        }

    def handle_commander(self, commander_socket, commander_address, commander_id):
        outbox = Queue()
        with self.lock:
            if commander_id in self.commanders:
                self.close_client(self.commanders[commander_id][0], self.outboxes[commander_id])
            self.commanders[commander_id] = (commander_socket, commander_address)
            self.outboxes[commander_id] = outbox
        print(f"[INFO] Commander {commander_id} connected to server")
        threading.Thread(target=self.handle_send, args=(commander_socket, outbox), daemon=True).start()

        while True:
            message = self.receive_message(commander_socket)
            if message is None:
                print(f"[INFO] Commander {commander_id} disconnected from server")
                break
            if message.get("message") == "received":
                self.forget_job(commander_id, message["task_id"])
            else:
                self.add_job(commander_id, message)

        with self.lock:
            if self.commanders[commander_id][0] is commander_socket:
                del self.commanders[commander_id]
                del self.outboxes[commander_id]
        self.close_client(commander_socket, outbox)

    def add_job(self, commander_id, message):
        task_id = message.get("task_id") or nanoid.generate(size=10)
        with self.lock:
            while True:
                # the same task sent again after a reconnect continues where it was
                if self.is_known(commander_id, task_id):
                    self.send_progress(commander_id)
                    if self.commander_status[commander_id] == "idle":
                        self.result_queue.put(commander_id)
                    return
                if self.commander_status.get(commander_id) != "busy" and commander_id not in self.adding_jobs:
                    break
                self.changed.wait()
            self.adding_jobs.add(commander_id)

        try:
            folder = f"server_blend_files/{commander_id}"
            file_name = message["file_name"]
            #create folder
            shutil.rmtree(f"{folder}/results", ignore_errors=True)
            os.makedirs(f"{folder}/results")
            #save file
            f = open(f"{folder}/{file_name}", "wb")
            f.write(message["file"])
            f.close()
            print(f"[INFO] File received from commander {commander_id}")

            with self.lock:
                no_of_frames = message["end_frame"] - message["start_frame"] + 1
                no_of_chunks = max(1, len(self.workers))
                self.jobs[commander_id] = {
                    "task_id": task_id,
                    "file_name": file_name,
                    "start_frame": message["start_frame"],
                    "end_frame": message["end_frame"],
                    "fps": message["fps"],
                    "frames_per_task": self.frames_per_task or -(-no_of_frames // no_of_chunks),
                    "completed": set(),
                    "received": 0
                }
                self.commander_status[commander_id] = "busy"
                self.unsynced_paths += [f"{folder}/{file_name}", folder, "server_blend_files"]
                self.version += 1
                self.events.write("JOB_ADDED", commander_id=commander_id, task_id=task_id, frames=no_of_frames)
                self.add_messages(commander_id, message["start_frame"], message["end_frame"])
        finally:
            with self.lock:
                self.adding_jobs.discard(commander_id)
                self.changed.notify_all()

    def is_known(self, commander_id, task_id):
        return commander_id in self.jobs and self.jobs[commander_id]["task_id"] == task_id

    def forget_job(self, commander_id, task_id):
        with self.lock:
            if self.is_known(commander_id, task_id) and self.commander_status[commander_id] == "idle":
                del self.jobs[commander_id]
                self.version += 1
                self.changed.notify_all()

    def add_messages(self, commander_id, start_frame, end_frame, first=False):
        # queues the frames of this range that are not completed yet, in chunks of consecutive frames
        job = self.jobs[commander_id]
        messages = []
        for frame_num in range(start_frame, end_frame + 1):
            if frame_num in job["completed"]:
                continue
            last = messages[-1]["message"] if messages else None
            if last and last["end_frame"] == frame_num - 1 and frame_num - last["start_frame"] < job["frames_per_task"]:
                last["end_frame"] = frame_num
            else:
                messages.append(self.create_message(commander_id, frame_num))
        queue = self.all_messages.setdefault(commander_id, deque())
        if first:
            queue.extendleft(reversed(messages))
        else:
            queue.extend(messages)

    def create_message(self, commander_id, frame_num):
        job = self.jobs[commander_id]
        message = {
            "task_id": job["task_id"],
            "file_name": job["file_name"],
            "start_frame": frame_num,
            "end_frame": frame_num,
            "fps": job["fps"]
        }
        return {
            "commander_id": commander_id,
            "message": message,
            "timestamp": time.time(),
            "message_id": nanoid.generate(size=10),
            "message_type": "task"
        }

    def next_message(self):
        # takes one message from each commander in turn
        for commander_id in list(self.all_messages):
            messages = self.all_messages.pop(commander_id)
            if messages:
                message = messages.popleft()
                self.all_messages[commander_id] = messages
                return message
        return None

    def receive_exactly(self, connection, size, on_data=None):
        data = bytearray(size)
        received = 0
        while received < size:
            count = connection.recv_into(memoryview(data)[received:received + DATA_SIZE_PER_PACKET])
            if count == 0:
                raise ConnectionError("the connection was closed")
            received += count
            if on_data is not None:
                on_data()
        return data

    def receive_message(self, connection, on_data=None):
        # returns None when the connection is lost or sends something that is not a message
        try:
            size = int(self.receive_exactly(connection, HEADER_SIZE, on_data))
            message = json.loads(self.receive_exactly(connection, size, on_data))  # Decode the JSON message
            if isinstance(message, dict):
                for name, file_size in message.pop("files", {}).items():
                    message[name] = self.receive_exactly(connection, file_size, on_data)
            return message
        except OSError as e:
            print(f"[ERROR] Failed to receive message: {e}")
            return None
        except ValueError as e:
            self.events.write("MESSAGE_INVALID", error=str(e))
            print(f"[ERROR] Failed to decode message: {e}")
            return None

    def send_message(self, message, conn):
        try:
            # files are sent as they are after the JSON, encoding a large one would stop every other thread
            files = {}
            if isinstance(message, dict):
                files = {name: value for name, value in message.items() if isinstance(value, bytes)}
                message = {name: value for name, value in message.items() if name not in files}
                message["files"] = {name: len(value) for name, value in files.items()}

            # Convert message to bytes using JSON serialization
            message_bytes = json.dumps(message).encode('utf-8')

            # Send the size of the message
            size_data = str(len(message_bytes)).encode('utf-8').ljust(HEADER_SIZE)
            conn.sendall(size_data)
            conn.sendall(message_bytes)
            for file in files.values():
                conn.sendall(file)
            return True

        except OSError as e:
            print(f"[ERROR] Failed to send message: {e}")
            return False

    def send_ack(self, conn, message="ACK"):
        try:
            ack_message = message.encode('utf-8').ljust(ACKNOWLEDGEMENT_SIZE)
            conn.send(ack_message)
        except socket.error as e:
            print(f"[ERROR] Failed to send acknowledgment: {e}")

    def wait_for_ack(self, conn, expected_ack="ACK"):
        try:
            # print(f"[INFO] Waiting for acknowledgment: {expected_ack}")
            ack = conn.recv(ACKNOWLEDGEMENT_SIZE)
            return ack.decode('utf-8').strip() == expected_ack
        except socket.error as e:
            print(f"[ERROR] Failed to receive acknowledgment: {e}")
            return False

if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, default=PORT)
    parser.add_argument("--frames-per-task", type=int, default=0, help="0 splits a job evenly over the connected workers")
    parser.add_argument("--grace-period", type=float, default=GRACE_PERIOD)
    parser.add_argument("--log-heartbeats", action="store_true")
    parser.add_argument("--beat-port", type=int, default=0, help="set by supervisor.py")
    parser.add_argument("--resume", action="store_true", help="set by supervisor.py")
    args = parser.parse_args()
    s = Server("0.0.0.0", args.port, args.resume, args.grace_period, args.frames_per_task, args.beat_port, args.log_heartbeats)
    s.start()
