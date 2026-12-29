from client import Client
from constants import PORT, HEARTBEAT_INTERVAL, LINK_TIMEOUT, RENDER_POLL
from events import EventLog
import argparse
import os
import subprocess
import threading
import time
import shutil

blender_path = "C:/Program Files/Blender Foundation/Blender 4.0/blender.exe"
output_format = "PNG"

class Worker(Client):
    def __init__(self, IP, port, blender=blender_path):
        super().__init__(IP, port)
        self.type = "worker"
        self.blender = blender
        self.current_task = None

        if not os.path.exists("worker_blend_files"):
            os.mkdir("worker_blend_files")
        self.events = EventLog("worker_blend_files/events.jsonl", self.ID)

    def start(self):
        threading.Thread(target=self.send_heartbeats, daemon=True).start()
        while True:
            self.connect()
            self.events.write("LINK_UP", pid=os.getpid())
            print(f"[INFO] Client {self.ID} connected to server")
            self.start_task_loop()
            self.events.write("LINK_DOWN")

    def greeting(self):
        # the server lets a worker that still holds its lease keep it
        task = self.current_task
        return super().greeting() + [{"token": task.token if task is not None else 0}]

    def send_heartbeats(self):
        next_heartbeat = time.monotonic()
        while True:
            if self.connected:
                self.send_message({"message_type": "heartbeat"})
            next_heartbeat = max(next_heartbeat + HEARTBEAT_INTERVAL, time.monotonic())
            time.sleep(max(0, next_heartbeat - time.monotonic()))

    def start_message_loop(self):
        while True:
            user_input = input("Enter message to send (or type 'exit' to quit): ")
            if user_input.lower() == 'exit':
                break
            self.send_message(user_input)

    def start_task_loop(self):
        while True:
            message = self.receive_message(LINK_TIMEOUT)
            if message is None:
                break
            message_type = message["message_type"]
            if message_type == "task":
                print("[INFO] Blender file received")
                self.drop_task()
                self.current_task = Task(self, message["token"], message["message"], message["file"])
                threading.Thread(target=self.current_task.run, daemon=True).start()
            elif self.current_task is not None and message.get("token") == self.current_task.token:
                if message_type == "ack":
                    self.current_task.acknowledged.add(message["frame_num"])
                elif message_type == "reject":
                    self.events.write("TASK_DROPPED", token=message["token"])
                    print("[INFO] Task was given to another worker")
                    self.drop_task()

    def drop_task(self):
        if self.current_task is not None:
            self.current_task.cancelled.set()
            self.current_task = None


class Task:
    def __init__(self, worker, token, task, file):
        self.worker = worker
        self.token = token
        self.task = task
        self.file = file
        self.frames = set(range(task["start_frame"], task["end_frame"] + 1))
        self.acknowledged = set()
        self.cancelled = threading.Event()
        # one folder per lease, so a render that was given up cannot mix its frames into a later one
        folder_name = os.path.abspath(f"worker_blend_files/{worker.ID}/{token}")
        self.folder_name = folder_name.replace("\\", "/")

    def run(self):
        process = None
        try:
            process = self.start_blender()
            finished = self.send_images(process)
        except OSError as e:
            print(f"[ERROR] Failed to render: {e}")
            finished = False
        if process is not None:
            process.kill()
            process.wait()
        shutil.rmtree(self.folder_name, ignore_errors=True)
        if not finished and not self.cancelled.wait(1):
            # if this message is lost, the next greeting tells the server that the task is not held anymore
            self.worker.current_task = None
            self.worker.send_message({"message_type": "failed", "token": self.token})

    def start_blender(self):
        file_name = self.task["file_name"]
        start_frame = self.task["start_frame"]
        end_frame = self.task["end_frame"]
        print(f"[INFO] Received task {self.task['task_id']} with file {file_name} from frame {start_frame} to {end_frame}")
        os.makedirs(f"{self.folder_name}/images")
        # write file
        f = open(f"{self.folder_name}/{file_name}", "wb")
        f.write(self.file)
        f.close()
        print(f"[INFO] File {file_name} written to {self.folder_name}")

        # execute blender
        command = [
            self.worker.blender,
            '-b', f'{self.folder_name}/{file_name}',
            '-o', f'{self.folder_name}/images/',
            '-F', output_format,
            '-x', '1',
            '-s', str(start_frame),
            '-e', str(end_frame),
            '-a'
        ]
        return subprocess.Popen(command, shell=False, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    def send_images(self, process):
        # returns False if blender stopped without rendering every frame
        sent = {}
        while not self.cancelled.is_set():
            exited = process.poll() is not None
            images = {int(name.split(".")[0]): name for name in os.listdir(f"{self.folder_name}/images")}
            waiting = self.frames - self.acknowledged
            if not waiting:
                return True
            if exited and not waiting <= images.keys():
                return False
            # blender may still be writing the newest image
            ready = sorted(images) if exited else sorted(images)[:-1]
            for frame_num in ready:
                # an image stays on disk until the server has it, and is sent again on every new connection
                link = self.worker.link
                if frame_num not in waiting:
                    os.remove(f"{self.folder_name}/images/{images[frame_num]}")
                elif sent.get(frame_num) != link and self.send_image(frame_num, images[frame_num]):
                    sent[frame_num] = link
            time.sleep(RENDER_POLL)
        return True

    def send_image(self, frame_num, name):
        f = open(f"{self.folder_name}/images/{name}", "rb")
        file = f.read()
        f.close()
        print(f"[INFO] Sending frame {frame_num}")
        return self.worker.send_message({
            "message_type": "frame",
            "token": self.token,
            "frame": file,
            "frame_num": frame_num,
            "fps": self.task["fps"]
        })


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--server", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=PORT)
    parser.add_argument("--blender", default=blender_path)
    args = parser.parse_args()
    w = Worker(args.server, args.port, args.blender)
    w.start()
