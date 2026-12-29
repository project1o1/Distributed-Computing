import nanoid
import random
import select
import socket
import threading
from constants import ACKNOWLEDGEMENT_SIZE, HEADER_SIZE, DATA_SIZE_PER_PACKET, BACKOFF_MIN, BACKOFF_MAX, CONNECT_TIMEOUT
import time
import json

class Client:
    def __init__(self, IP, port):
        self.IP = IP
        self.port = port
        self.ID = nanoid.generate(size=10)
        self.socket = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.send_lock = threading.Lock()
        self.connected = False
        # counts the connections made so far
        self.link = 0

    def wait_for_ack(self, expected_ack="ACK"):
        try:
            ack = self.socket.recv(ACKNOWLEDGEMENT_SIZE)
            return ack.decode('utf-8').strip() == expected_ack
        except socket.error as e:
            print(f"[ERROR] Failed to receive acknowledgment: {e}")
            return False

    def send_ack(self, message="ACK"):
        try:
            # print(f"[INFO] Sending acknowledgment: {message}")
            self.socket.send(message.encode('utf-8').ljust(ACKNOWLEDGEMENT_SIZE))
        except socket.error as e:
            print(f"[ERROR] Failed to send acknowledgment: {e}")
            return False
        return True

    def greeting(self):
        return [self.type, self.ID]

    def connect(self, retry=True):
        # waits 20 ms, doubling up to 500 ms, plus or minus 25% so that clients do not all return at once
        delay = BACKOFF_MIN
        while True:
            connection = None
            try:
                connection = socket.create_connection((self.IP, self.port), timeout=CONNECT_TIMEOUT)
                connection.settimeout(None)
                connection.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                with self.send_lock:
                    self.socket.close()
                    self.socket = connection
                    self.link += 1
                    for message in self.greeting():
                        self.write_message(message)
                    self.connected = True
                return
            except socket.error as e:
                if connection is not None:
                    connection.close()
                if not retry:
                    raise
                print(f"[ERROR] Failed to connect to server: {e}")
            time.sleep(delay * random.uniform(0.75, 1.25))
            delay = min(delay * 2, BACKOFF_MAX)

    def write_message(self, message):
        # files are sent as they are after the JSON, encoding a large one would stop every other thread
        files = {}
        if isinstance(message, dict):
            files = {name: value for name, value in message.items() if isinstance(value, bytes)}
            message = {name: value for name, value in message.items() if name not in files}
            message["files"] = {name: len(value) for name, value in files.items()}

        # Convert message to bytes using JSON serialization
        message_bytes = json.dumps(message).encode('utf-8')

        # Send the size of the message
        self.socket.sendall(str(len(message_bytes)).encode('utf-8').ljust(HEADER_SIZE))
        self.socket.sendall(message_bytes)
        for file in files.values():
            self.socket.sendall(file)

    def send_message(self, message):
        try:
            with self.send_lock:
                if not self.connected:
                    return False
                self.write_message(message)
            return True

        except socket.error as e:
            print(f"[ERROR] Failed to send message: {e}")
            return False

    def receive_exactly(self, size, timeout):
        data = bytearray(size)
        received = 0
        while received < size:
            if not select.select([self.socket], [], [], timeout)[0]:
                raise socket.timeout("the server is silent")
            count = self.socket.recv_into(memoryview(data)[received:received + DATA_SIZE_PER_PACKET])
            if count == 0:
                raise ConnectionError("the server closed the connection")
            received += count
        return data

    def receive_message(self, timeout=None):
        # returns None when the connection is lost, connect() opens a new one
        try:
            size = int(self.receive_exactly(HEADER_SIZE, timeout))
            message = json.loads(self.receive_exactly(size, timeout))  # Decode the JSON message
            if isinstance(message, dict):
                for name, file_size in message.pop("files", {}).items():
                    message[name] = self.receive_exactly(file_size, timeout)
            return message

        except (socket.error, ValueError) as e:
            print(f"[ERROR] Failed to receive message: {e}")
            self.connected = False
            try:
                self.socket.shutdown(socket.SHUT_RDWR)
            except socket.error:
                pass
            return None
