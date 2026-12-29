import json
import os
import socket
import stat
import tempfile
import threading
import unittest
from unittest import mock
import client
from app import Worker
from constants import BACKOFF_MAX, BACKOFF_MIN, HEADER_SIZE

class BackoffTest(unittest.TestCase):
    def test_backoff_doubles_to_a_limit(self):
        c = client.Client("127.0.0.1", 1)
        c.type = "worker"
        delays = []

        def sleep(delay):
            delays.append(delay)
            if len(delays) == 8:
                raise KeyboardInterrupt

        with mock.patch.object(client.socket, "create_connection", side_effect=ConnectionRefusedError), \
                mock.patch.object(client.time, "sleep", sleep), self.assertRaises(KeyboardInterrupt):
            c.connect()
        for i, delay in enumerate(delays):
            base = min(BACKOFF_MIN * 2 ** i, BACKOFF_MAX)
            self.assertTrue(base * 0.75 <= delay <= base * 1.25)

class WorkerTest(unittest.TestCase):
    def setUp(self):
        self.old_folder = os.getcwd()
        self.folder = tempfile.TemporaryDirectory()
        os.chdir(self.folder.name)
        f = open("blender.sh", "w")
        f.write('#!/bin/sh\nfor i in 1 2 3; do echo "image $i" > "${4}000$i.png"; done\n')
        f.close()
        os.chmod("blender.sh", stat.S_IRWXU)
        self.listener = socket.create_server(("127.0.0.1", 0))
        self.listener.settimeout(5)
        worker = Worker("127.0.0.1", self.listener.getsockname()[1], os.path.abspath("blender.sh"))
        threading.Thread(target=worker.start, daemon=True).start()

    def tearDown(self):
        os.chdir(self.old_folder)
        self.folder.cleanup()

    def accept(self):
        self.server = self.listener.accept()[0]
        self.server.settimeout(5)
        return [self.receive() for _ in range(3)]

    def receive(self):
        size = int(self.server.recv(HEADER_SIZE, socket.MSG_WAITALL))
        message = json.loads(self.server.recv(size, socket.MSG_WAITALL))
        if isinstance(message, dict):
            for file_size in message.pop("files").values():
                self.server.recv(file_size, socket.MSG_WAITALL)
        return message

    def receive_frames(self, count):
        frames = []
        while len(frames) < count:
            message = self.receive()
            if message["message_type"] == "frame":
                frames.append(message["frame_num"])
        return frames

    def send(self, message):
        data = json.dumps(message).encode('utf-8')
        self.server.sendall(str(len(data)).encode('utf-8').ljust(HEADER_SIZE) + data)

    def test_unacknowledged_frames_are_sent_again_after_a_reconnect(self):
        self.assertEqual(self.accept()[2], {"token": 0})
        task = {"task_id": "t1", "file_name": "balls.blend", "start_frame": 1, "end_frame": 3, "fps": 24}
        self.send({"message_type": "task", "token": 7, "message": task, "files": {"file": 0}})
        self.assertEqual(self.receive_frames(3), [1, 2, 3])
        self.send({"message_type": "ack", "token": 7, "frame_num": 1})
        # closing with unread heartbeats would reset the connection and could lose the ack
        self.server.shutdown(socket.SHUT_WR)
        old = self.server
        self.assertEqual(self.accept()[2], {"token": 7})
        self.assertEqual(self.receive_frames(2), [2, 3])
        old.close()
        self.server.close()

if __name__ == "__main__":
    unittest.main()
