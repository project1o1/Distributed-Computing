import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from checkpoint import CheckpointStore, decode, encode
from constants import HEADER_SIZE, MAX_RESTARTS, RESTART_WINDOW
from health import WorkerHealth
from supervisor import Supervisor

HERE = os.path.dirname(os.path.abspath(__file__))

class FolderTest(unittest.TestCase):
    def setUp(self):
        self.old_folder = os.getcwd()
        self.folder = tempfile.TemporaryDirectory()
        os.chdir(self.folder.name)

    def tearDown(self):
        os.chdir(self.old_folder)
        self.folder.cleanup()

class HealthTest(unittest.TestCase):
    def test_silence_goes_suspect_then_dead(self):
        health = WorkerHealth(0, 0.1)
        self.assertIsNone(health.check(0.15))
        self.assertEqual(health.check(0.16), "suspect")
        self.assertIsNone(health.check(0.25))
        self.assertEqual(health.check(0.27), "dead")

    def test_slow_is_not_dead(self):
        health = WorkerHealth(0, 0.1)
        health.check(0.16)
        self.assertTrue(health.heard(0.2))
        self.assertIsNone(health.check(0.3))

    def test_server_stall_is_not_blamed_on_the_worker(self):
        health = WorkerHealth(0, 0.1)
        health.excuse(0.4, 0.41)
        self.assertIsNone(health.check(0.41))

class CheckpointTest(FolderTest):
    def test_damaged_bytes_are_found(self):
        good = encode({"epoch": 3})
        self.assertEqual(decode(good), {"epoch": 3})
        for i in range(len(good)):
            bad = bytearray(good)
            bad[i] ^= 0x10
            self.assertIsNone(decode(bytes(bad)))
            self.assertIsNone(decode(good[:i]))

    def test_damaged_newest_slot_falls_back_to_the_older_one(self):
        store = CheckpointStore(".")
        store.save({"epoch": 1})
        store.save({"epoch": 2})
        newest = store.paths[store.sequence % 2]
        f = open(newest, "wb")
        f.close()
        store = CheckpointStore(".")
        state, missing, invalid = store.load()
        self.assertEqual((state["epoch"], missing, invalid), (1, [], [newest]))
        store.save({"epoch": 3})
        self.assertEqual(store.load()[0]["epoch"], 3)
        self.assertEqual(store.load()[2], [])

class SupervisorTest(FolderTest):
    def test_fourth_restart_in_the_window_is_refused(self):
        supervisor = Supervisor([])
        self.assertTrue(all(supervisor.may_restart(i) for i in range(MAX_RESTARTS)))
        self.assertFalse(supervisor.may_restart(RESTART_WINDOW - 0.1))
        self.assertTrue(supervisor.may_restart(RESTART_WINDOW))

    def test_crashing_server_ends_in_safe_mode(self):
        # the port is taken, so every start fails
        taken = socket.create_server(("0.0.0.0", 0))
        process = subprocess.Popen([sys.executable, f"{HERE}/supervisor.py", "--port", str(taken.getsockname()[1])],
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        names = []
        deadline = time.monotonic() + 10
        while "SAFE_MODE" not in names and time.monotonic() < deadline:
            time.sleep(0.05)
            if os.path.exists("server_blend_files/events.jsonl"):
                f = open("server_blend_files/events.jsonl")
                names = [json.loads(line)["name"] for line in f.read().splitlines()]
                f.close()
        process.terminate()
        process.wait()
        taken.close()
        self.assertEqual(names.count("SERVER_SPAWN"), 1 + MAX_RESTARTS)
        self.assertEqual(names[-1], "SAFE_MODE")

class Peer:
    # speaks the wire protocol by hand, so a test decides exactly what is sent
    def __init__(self, port, *greeting):
        self.socket = socket.create_connection(("127.0.0.1", port), timeout=5)
        for message in greeting:
            self.send(message)

    def send(self, message, file=b""):
        data = json.dumps(message).encode('utf-8')
        self.socket.sendall(str(len(data)).encode('utf-8').ljust(HEADER_SIZE) + data + file)

    def send_frame(self, token, frame_num, image=b"image"):
        self.send({"message_type": "frame", "token": token, "frame_num": frame_num, "fps": 24, "files": {"frame": len(image)}}, image)

    def receive(self, message_type):
        # skips the other messages, such as answers to heartbeats
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            size = int(self.socket.recv(HEADER_SIZE, socket.MSG_WAITALL))
            message = json.loads(self.socket.recv(size, socket.MSG_WAITALL))
            for file_size in message["files"].values():
                self.socket.recv(file_size, socket.MSG_WAITALL)
            if message.get("message_type", message.get("message")) == message_type:
                return message
        raise AssertionError(f"no {message_type} was received")

class ServerTest(FolderTest):
    def setUp(self):
        super().setUp()
        reserved = socket.create_server(("127.0.0.1", 0))
        self.port = reserved.getsockname()[1]
        reserved.close()
        self.peers = []
        self.start_server()
        self.commander = self.connect("commander", "c1")
        self.job = {"task_id": "t1", "file_name": "balls.blend", "files": {"file": 0}, "start_frame": 1, "end_frame": 6, "fps": 24}
        self.commander.send(self.job)

    def tearDown(self):
        self.server.kill()
        self.server.wait()
        for peer in self.peers:
            peer.socket.close()
        super().tearDown()

    def start_server(self, *args):
        self.server = subprocess.Popen([sys.executable, f"{HERE}/app.py", "--port", str(self.port), "--frames-per-task", "2", "--grace-period", "0.1", *args],
                                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    def connect(self, *greeting):
        deadline = time.monotonic() + 5
        while True:
            try:
                peer = Peer(self.port, *greeting)
                break
            except ConnectionRefusedError:
                self.assertLess(time.monotonic(), deadline)
                time.sleep(0.01)
        self.peers.append(peer)
        return peer

    def get_progress(self):
        # sending the job again asks how many of its frames are finished
        commander = self.connect("commander", "c1")
        commander.send(self.job)
        return commander.receive("frame_rendered")["rendered"]

    def wait_for_checkpoint(self, completed):
        deadline = time.monotonic() + 5
        while True:
            job = CheckpointStore("server_blend_files").load()[0]["jobs"].get("c1")
            if job is not None and job["completed"] == completed:
                return job
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.01)

    def keep_alive(self, peer):
        def beat():
            try:
                while True:
                    peer.send({"message_type": "heartbeat"})
                    time.sleep(0.05)
            except OSError:
                pass
        threading.Thread(target=beat, daemon=True).start()

    def test_result_of_a_dead_worker_is_rejected(self):
        first = self.connect("worker", "w1", {"token": 0})
        old = first.receive("task")
        first.send_frame(old["token"], 1)
        first.receive("ack")
        first.socket.close()
        second = self.connect("worker", "w2", {"token": 0})
        self.keep_alive(second)
        task = second.receive("task")
        time.sleep(0.2)
        second.send_frame(task["token"], 3)
        second.send_frame(task["token"], 4)
        # the interrupted frame comes before the frames nobody has started
        task = second.receive("task")
        self.assertEqual((task["message"]["start_frame"], task["message"]["end_frame"]), (2, 2))
        self.assertGreater(task["token"], old["token"])

        late = self.connect("worker", "w1", {"token": old["token"]})
        late.send_frame(old["token"], 2)
        self.assertNotIn("frame_num", late.receive("reject"))
        self.assertEqual(late.receive("reject")["frame_num"], 2)
        self.assertEqual(self.get_progress(), 3)

    def test_worker_that_reconnects_in_time_keeps_its_lease(self):
        worker = self.connect("worker", "w1", {"token": 0})
        token = worker.receive("task")["token"]
        worker.socket.close()
        worker = self.connect("worker", "w1", {"token": token})
        worker.send_frame(token, 1)
        self.assertEqual(worker.receive("ack")["frame_num"], 1)

    def test_same_frame_and_same_job_count_once(self):
        worker = self.connect("worker", "w1", {"token": 0})
        self.keep_alive(worker)
        token = worker.receive("task")["token"]
        for _ in range(2):
            worker.send_frame(token, 1)
            worker.receive("ack")
        self.assertEqual(self.get_progress(), 1)
        self.assertEqual(self.wait_for_checkpoint([1])["received"], 1)

    def test_restart_uses_a_new_epoch_and_keeps_finished_frames(self):
        worker = self.connect("worker", "w1", {"token": 0})
        self.keep_alive(worker)
        token = worker.receive("task")["token"]
        worker.send_frame(token, 1)
        worker.receive("ack")
        self.wait_for_checkpoint([1])
        self.server.kill()
        self.server.wait()
        self.start_server("--resume")

        worker = self.connect("worker", "w1", {"token": token})
        self.keep_alive(worker)
        worker.send_frame(token, 2)
        self.assertNotIn("frame_num", worker.receive("reject"))
        self.assertEqual(worker.receive("reject")["frame_num"], 2)
        task = worker.receive("task")
        self.assertGreater(task["token"] >> 32, token >> 32)
        self.assertEqual((task["message"]["start_frame"], task["message"]["end_frame"]), (2, 3))
        self.assertEqual(self.get_progress(), 1)

    def test_damaged_newest_checkpoint_loses_nothing_and_counts_nothing_twice(self):
        worker = self.connect("worker", "w1", {"token": 0})
        self.keep_alive(worker)
        tokens = [worker.receive("task")["token"]]
        for frame_num in (1, 2):
            worker.send_frame(tokens[0], frame_num)
            self.wait_for_checkpoint(list(range(1, frame_num + 1)))
        # this lease is newer than both checkpoints
        tokens.append(worker.receive("task")["token"])

        # the first time only the damaged slot has frame 2, the second time both slots were written by the restart
        for _ in range(2):
            self.server.kill()
            self.server.wait()
            store = CheckpointStore("server_blend_files")
            store.load()
            f = open(store.paths[store.sequence % 2], "wb")
            f.close()
            self.start_server("--resume")
            worker = self.connect("worker", "w1", {"token": tokens[-1]})
            self.keep_alive(worker)
            task = worker.receive("task")
            self.assertEqual((task["message"]["start_frame"], task["message"]["end_frame"]), (2, 3))
            worker.send_frame(tokens[-1], 3, b"late")
            self.assertEqual(worker.receive("reject")["frame_num"], 3)
            tokens.append(task["token"])

        for frames in ((2, 3), (4, 5), (6,)):
            for frame_num in frames:
                worker.send_frame(tokens[-1], frame_num)
            if frame_num < 6:
                tokens.append(worker.receive("task")["token"])
        self.assertEqual(self.wait_for_checkpoint([1, 2, 3, 4, 5, 6])["received"], 6)
        self.assertEqual(tokens, sorted(set(tokens)))
        for frame_num in range(1, 7):
            f = open(f"server_blend_files/c1/results/{frame_num}.png", "rb")
            self.assertEqual(f.read(), b"image")
            f.close()

    def test_restart_renders_a_finished_frame_again_if_its_file_is_gone(self):
        worker = self.connect("worker", "w1", {"token": 0})
        self.keep_alive(worker)
        token = worker.receive("task")["token"]
        worker.send_frame(token, 1)
        worker.send_frame(token, 2)
        self.wait_for_checkpoint([1, 2])
        self.server.kill()
        self.server.wait()
        os.remove("server_blend_files/c1/results/1.png")
        self.start_server("--resume")
        message = self.connect("worker", "w2", {"token": 0}).receive("task")["message"]
        self.assertEqual((message["start_frame"], message["end_frame"]), (1, 1))
        self.assertEqual(self.get_progress(), 1)

if __name__ == "__main__":
    unittest.main()
