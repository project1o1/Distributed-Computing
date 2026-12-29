ACKNOWLEDGEMENT_SIZE = 64
HEADER_SIZE = 256
DATA_SIZE_PER_PACKET = 2**20
MAX_PACKET_SIZE = 1024
PORT = 9000

# all times are in seconds
TICK = 0.005
HANDSHAKE_TIMEOUT = 5

HEARTBEAT_INTERVAL = 0.05
MISSED_HEARTBEATS = 3
# one heartbeat interval plus 4 times the worst heartbeat jitter measured by the campaign
GRACE_PERIOD = 0.09
# renewed by every frame, so it has to outlast the slowest single frame
LEASE_TIMEOUT = 600

CHECKPOINT_INTERVAL = 0.02

BEAT_INTERVAL = 0.02
HANG_TIMEOUT = 0.25
START_TIMEOUT = 3
MAX_RESTARTS = 3
RESTART_WINDOW = 10

EXIT_NO_CHECKPOINT = 4
