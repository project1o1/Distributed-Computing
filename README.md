### Project Name - `Parallel Pilot`

- We created a peer-to-peer resource sharing system that takes the workload off a client
and distributes it to workers in the network, which process these tasks simultaneously
there by decreasing the processing time(rendering time, model training time, etc.)
- There are Clients and workers connected to the server. When a client shares a task to be
processed, for example, take a 3d animation with 1200 frames.
- This task is sent to the server, which in turn distributes the workload to available
workers, for example take there are 30 workers, where each worker would get a task to
render 40 frames.
- After each worker completed their respective tasks, all the results are gathered at the
server and sent to the respective client.
- Instead of a single client rendering 1200 frames, each worker will only have to render 40
frames, which decreases the rendering time drastically(30 times faster in this case).
- This can also be implemented for training deep neural networks, which brings down the
training time from multiple days to few hours.

### Demo
[Video Link](https://www.youtube.com/watch?v=OpQKDA0wxUs&ab_channel=VishalSai)

### Architecture

![Architecture](https://i.imgur.com/I50BdUt.png)


## Running the project

- Clone the repository
- Install the required packages using `pip install -r requirements.txt`

- Load Balancer
  - `cd "load balancer"`
  - `python supervisor.py` or `python3 supervisor.py` to start the load balancer and restart it when it fails
  - `python app.py` or `python3 app.py` to start the load balancer alone

- Worker
  - `cd worker`
  - `python app.py` or `python3 app.py` to start the worker

- website
  - `cd "client frontend"`
  - `npm install` to install the required packages
  - `npm run dev` to start the website

- client backend
  - `cd "client backend"`
  - `mkdir commander_output` to create a directory for the task results
  - Set `MYSQL_PASSWORD` to the password of your MySQL database. `MYSQL_HOST`, `MYSQL_USER` and
    `MYSQL_DATABASE` are optional, the defaults are `localhost`, `root` and `hackdata`
  - `python app.py` or `python3 app.py` to start the client backend


### Note: Please update the constants and urls before running the project

### Note: For Workers update the blender_path in the app.py file to the path of the blender executable in your system, or pass it with `--blender`. `--server` and `--port` set the address of the load balancer


### Components

1. **Client**: The client is the user who wants to perform a heavy computational task. The client
   will be able to upload the task to the server and will be able to monitor the progress of the
   task.
   - **Client UI**: The client will have a user interface to upload the task to the server and to
     monitor the progress of the task.
   - **Client API**: The client will have an API to communicate with the server. The client will be
     able to upload the task to the server and will be able to monitor the progress of the task.
2. **Load Balancer**: The load balancer will be used to distribute the tasks to the workers. The
   load balancer will be able to distribute the tasks to the workers based on the availability of the
   workers.
3. **Worker**: The worker is the client who has the resources to perform the heavy computational
   tasks. The worker will be able to receive the tasks from the server and will be able to perform
   the tasks. The worker will also be able to update the server about the progress of the tasks.
4. **Database**: The database will be used to store the tasks and the progress of the tasks. The
   database will be used by the server to store the tasks and the progress of the tasks. The
   database will also be used by the clients to monitor the progress of the tasks.

## Fault Tolerance

A worker, the network or the load balancer can fail in the middle of a job. The finished frames are
kept, the interrupted frames go to another worker, and every frame is counted once.

- **Heartbeats**: A worker sends a heartbeat every 50 ms. After 3 missed heartbeats, or a lost
  connection, it is a suspect. A suspect keeps its frames but gets no new work. It is dead only when
  the grace period also passes, so a slow worker is not treated as a dead one. The grace period is one
  heartbeat interval plus 4 times the worst heartbeat jitter we measured.
- **Leases**: Every task is a lease with a token that only goes up. When a worker is dead, its lease
  ends and the unfinished frames go to the front of the queue. A result with an old token is rejected.
  A frame that arrives twice is counted once.
- **Checkpoints**: The jobs and their finished frames are saved in two files in turn, each with a CRC.
  If the newest file is damaged, the server uses the older one and renders the missing frames again.
  Each start of the server saves a new epoch, the high part of every token, before it hands out work.
- **Supervisor**: `supervisor.py` restarts the server when it crashes or gives no sign of life for
  250 ms. After 3 restarts in 10 seconds it goes to safe mode, where the server stays down and the
  checkpoints are not touched.
- **Reconnect**: Workers and clients connect again after 20 ms, doubling up to 500 ms, with random
  jitter. A client sends its job again with the same id and gets the rest of the results.
- **Event log**: `server_blend_files/events.jsonl` and `worker_blend_files/events.jsonl` have one JSON
  line for each event. Codes starting with F are faults. `events.py` has the list.

### Results

Originally, Parallel Pilot ran with a Raspberry Pi as the coordinator (`load balancer`) assigning
Blender frames to roughly 5 laptops on a local network and consolidating the results.

`fault injection/campaign.py` runs a real supervisor, server and 4 workers over loopback on one
machine, and breaks one of them in the middle of a job of 120 frames. Blender is replaced by a
script that takes 40 ms for each frame.

| fault | detection p50 / p95 / max (ms) | recovery p50 / p95 / max (ms) | duplicates | lost | stale rejected | completed |
|---|---:|---:|---:|---:|---:|---:|
| no fault | n/a | n/a | 0 | 0 | 0 | 30/30 |
| worker kill -9 | 1.2 / 1.6 / 1.9 | 113.9 / 176.2 / 180.9 | 0 | 0 | 30 | 30/30 |
| worker SIGSTOP (brief) | 137.8 / 152.0 / 152.3 | 0.1 / 0.2 / 0.3 | 0 | 0 | 0 | 30/30 |
| worker SIGSTOP (long) | 137.7 / 151.6 / 154.2 | 251.4 / 294.7 / 304.3 | 0 | 0 | 7 | 30/30 |
| network silence | 140.2 / 149.6 / 149.8 | 253.7 / 292.9 / 322.7 | 0 | 0 | 1 | 30/30 |
| server kill -9 | 3.1 / 7.3 / 7.7 | 71.3 / 80.5 / 83.4 | 0 | 0 | 35 | 30/30 |
| server SIGSTOP | 238.6 / 251.6 / 253.5 | 311.8 / 327.0 / 327.4 | 0 | 0 | 33 | 30/30 |
| corrupt checkpoint | 52.8 / 58.1 / 58.6 | 71.1 / 78.4 / 81.3 | 0 | 0 | 38 | 30/30 |

We ran each fault 30 times, 240 runs in total with 4 at once, on 29 December 2026 on one Apple M4 Pro
laptop. The heartbeat jitter was at most 9.8 ms, which gives a grace period of 89 ms.

- **Detection** is the time from the fault to the first event about it in the log.
- **Recovery** is the time from the fault until the interrupted frame goes to another worker. For
  server faults it is the time until the new server hands out its first task, and for the brief
  SIGSTOP it is the time from SIGCONT until the worker is alive again.
- **Duplicates and lost** come from the zip that the client receives, where every frame is compared
  with the expected one, and from the number of results the server counted.
- **Stale rejected**: After a worker is killed or the server restarts, the campaign also sends a wrong
  result with the old token, and the run fails if the server accepts it.

The numbers of every run are in `fault injection/results/campaign.csv`.

### Limits

- Everything ran on one machine. On a real network the jitter has to be measured again and
  `GRACE_PERIOD` in `constants.py` updated.
- Nothing restarts the supervisor. If it dies, the server keeps running without it.
- If both checkpoints are damaged, the server stays down in safe mode.
- A frame may be rendered more than once, but it is counted once.

### Testing

- `cd "load balancer"` or `cd worker`, then `python -m unittest`
- `cd "fault injection"`, then `python demo.py` to run one live trial each of `worker kill -9`,
  `worker SIGSTOP (brief)` and `corrupt checkpoint` in a few seconds without modifying `results/`
  (or pass specific fault names, e.g. `python demo.py "corrupt checkpoint"`)
- `cd "fault injection"`, then `python campaign.py`. It needs macOS or Linux and takes about 5
  minutes

## Tech Stack

- Server side
  - FastAPI for handling Client requests
  - Sockets for task assignment and other communications
  - File blobs for task and result storage
- Worker side
  - Socket tools for communication
  - Threading architecture for multiprocessing
- Website
  - ReactJS
  - Vanilla CSS
- Database
  - MySQL for task and result storage (local)
  - Clerk for user authentication
