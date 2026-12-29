# parallel-pilot-ft

A fault-tolerant rebuild of [Parallel Pilot](../README.md), a Python TCP load balancer that split render jobs across worker machines. Pavan Manish and Vishal Sai built the original together. The `ft/` folder in this repository contains a Rust rewrite of its load balancer and worker, and shares no code with it.

The original had no heartbeats, no re-queue when a worker disappeared, and no saved progress. If a worker died, its frames were lost. If the server died, the job was lost. This version keeps the same shape, one coordinator handing tasks to many workers, and adds the parts needed to survive those faults.

The "work" here is a sleep plus a small deterministic hash. No rendering happens. The project is about what happens around the work.

## Processes

```
supervisor ──spawns, watches──> coordinator <──TCP──> worker 1..N
                                    │
                                    └── ckpt.a / ckpt.b
```

All three roles are one binary, `ppft`. The only dependency is `libc`. Every loop runs on a fixed 5 ms tick with absolute deadlines. A late tick skips the missed slots and does not burst to catch up.

## State machines

**Node** (`src/node.rs`), the coordinator's view of a worker:

| from | event | to |
|---|---|---|
| any | hello | ALIVE |
| ALIVE | silent for more than 3 heartbeat intervals | SUSPECT |
| ALIVE | connection lost | SUSPECT |
| SUSPECT | any valid frame | ALIVE |
| SUSPECT | grace period passes | DEAD |

A SUSPECT worker keeps its lease but gets no new work. A DEAD worker loses its lease, and only a new hello brings it back.

**Lease** (`src/lease.rs`), one per task:

| from | event | to |
|---|---|---|
| PENDING | grant with a new token | LEASED |
| LEASED | result with the matching token | DONE |
| LEASED | deadline passes, or the worker is DEAD or restarted | PENDING |
| DONE | the same token again | DONE, acknowledged again, not counted |
| any | result with any other token | unchanged, result rejected |

**Coordinator** (`src/coordinator.rs`):

| from | condition | to |
|---|---|---|
| RECOVERING | checkpoint loaded, no live worker | WAITING |
| WAITING | a worker is ALIVE | RUNNING |
| RUNNING | no worker is ALIVE | WAITING |
| any | every task DONE, last checkpoint not on disk | DRAINING |
| any | every task DONE and on disk | COMPLETE |

**Supervisor** (`src/supervisor.rs`): STARTING goes to RUNNING on the first beat. A crash or a hang kills and reaps the coordinator, then starts a new one. A fourth restart within 10 s, or two invalid checkpoints, leads to SAFE MODE. In safe mode the coordinator stays down and the checkpoints stay untouched until someone restarts the supervisor.

## How a task is counted once

- A token is `epoch << 32 | counter`. Each coordinator start raises the epoch and writes it to both checkpoint slots before it issues a token. Losing either slot cannot bring an old epoch back.
- A result counts only if its token matches the open lease. Everything else is logged as stale and rejected.
- The coordinator acknowledges a result only after the checkpoint holding it is on disk. A worker keeps its result until then and sends it again after a reconnect.
- A checkpoint is written to a temporary file, synced, renamed over the older slot, and the directory is synced. A CRC-32 covers the whole file. If the newest slot is bad, the coordinator loads the older one and computes the missing tasks again.
- Checkpoint writes happen on their own thread, so a slow disk does not delay a heartbeat deadline.

Leases are not saved. After a coordinator restart, unfinished tasks go back to PENDING and any result still in progress is rejected. That costs at most one repeated task per worker, plus whatever a corrupt slot rolled back.

## Bounds

Each connection has a 64-frame input buffer and a 64-frame output queue. The checkpoint thread and the compute thread each take one job at a time. There are at most 32 connections and 4096 tasks. A full output queue drops the connection.

## Timing

| parameter | value | reason |
|---|---|---|
| heartbeat interval | 50 ms | |
| K, misses before SUSPECT | 3 | 150 ms of silence |
| measured heartbeat jitter | p50 0.02 ms, p99 10.01 ms, max 16.34 ms | 2,804 arrivals over 12 fault-free runs |
| grace period, SUSPECT to DEAD | 116 ms | one heartbeat interval plus 4 times the maximum jitter |
| lease | 1000 ms, not renewed | catches a stuck compute thread. Task time is limited to 500 ms |
| checkpoint interval | 20 ms when there is something new | |
| checkpoint write limit | 2 s | then the coordinator exits and is restarted |
| coordinator beat to supervisor | 20 ms | |
| hang timeout | 250 ms | |
| start timeout | 3 s | |
| restart limit | 3 per 10 s | then safe mode |
| worker link timeout | 500 ms without a frame | |
| reconnect backoff | 20 ms doubling to 500 ms, plus or minus 25% | a worker exits after 30 s without a link |

Jitter is how late a heartbeat arrives at the coordinator, compared with the interval. The campaign measures it first, at the same parallelism as the fault runs, and derives the grace period from it.

Input is always read before a deadline is judged. If the coordinator or supervisor finds that it was itself paused, it does not blame the other side for that time.

## Fault-injection campaign

Eight conditions, 30 runs each, 240 runs in total. Each run has 120 tasks of 40 ms on 4 workers. Four runs were in flight at once. Measured on 29 December 2026 on an Apple M4 Pro laptop with macOS 27.2, debug build, everything over loopback.

| fault | detection p50 / p95 / max (ms) | recovery p50 / p95 / max (ms) | duplicates | lost | stale rejected | completed | as designed |
|---|---:|---:|---:|---:|---:|---:|---:|
| no fault | n/a | n/a | 0 | 0 | 0 | 30/30 | 29/30 |
| worker `kill -9` | 6.3 / 10.7 / 12.0 | 137.4 / 167.6 / 180.5 | 0 | 0 | 0 | 30/30 | 30/30 |
| worker SIGSTOP for 179 ms | 133.1 / 147.8 / 152.9 | 3.3 / 6.8 / 7.9 | 0 | 0 | 0 | 30/30 | 30/30 |
| worker SIGSTOP for 700 ms | 131.2 / 152.7 / 153.4 | 266.6 / 295.1 / 301.5 | 0 | 0 | 30 | 30/30 | 30/30 |
| network silence for 700 ms | 132.0 / 154.4 / 157.0 | 270.9 / 305.4 / 308.0 | 0 | 0 | 28 | 30/30 | 29/30 |
| coordinator `kill -9` | 6.6 / 12.9 / 14.2 | 78.4 / 105.9 / 116.4 | 0 | 0 | 99 | 30/30 | 29/30 |
| coordinator SIGSTOP | 249.0 / 257.8 / 259.1 | 334.2 / 364.5 / 364.9 | 0 | 0 | 105 | 30/30 | 29/30 |
| corrupt newest checkpoint | 28.7 / 38.2 / 39.0 | 80.7 / 110.0 / 116.6 | 0 | 0 | 120 | 30/30 | 29/30 |

The per-run numbers are in [results/campaign.csv](results/campaign.csv).

What the columns measure:

- **Detection** runs from the injection to the first fault event about it. That is SUSPECT for a worker, the supervisor's crash or hang event for a coordinator, and the rejected slot for a corrupt checkpoint. Silence counts from the last heartbeat, so detection can come before the full 150 ms or 250 ms.
- **Recovery** runs from the injection until the interrupted task is leased to another worker. For coordinator faults it runs until the new coordinator grants its first lease. For the 179 ms stop it runs from SIGCONT until the worker is ALIVE again.
- **Percentiles** are nearest-rank. With 30 runs, p95 is the 29th value, so treat it as close to the maximum.
- **Corrupt checkpoint** cycles through a flipped bit, a truncated file and a zeroed file. The harness damages the newest slot and then kills the coordinator.
- **Network silence** uses a relay in front of one worker that stops forwarding and keeps the sockets open.

### Runs that were not as designed

Five runs are marked because two coordinator ticks were 54 to 84 ms apart where the design calls for 5 ms. All five finished with correct totals and no healthy worker was suspected. The gaps fall into two moments. Coordinators from separate runs resumed within 0.1 ms of each other at the first and within 2 ms at the second, which points to a pause of the whole laptop. I did not find what caused it.

Two network-silence runs had no stale result to reject. In both, the link went silent less than 0.2 ms after the grant, so the worker received neither the acknowledgement for its previous result nor the new task. It sent the previous result again after reconnecting, and the coordinator recognised it as already counted.

### How the totals are checked

The harness reads the final checkpoint from disk and compares every value and the running sum with values it computes itself. None differed. Each task also has a counter of how many times its result was added. The harness then replays the event log. Every token must be larger than all earlier ones, and every accepted result must match the lease open at that moment. The replay covered 29,239 leases and found no violation.

To check the checks, I broke fencing in two scratch copies. One counted every result it received, and the harness reported duplicates. The other accepted a stale result once, which leaves the totals correct, and the log replay flagged it.

## Event log

Every process appends JSON lines to `events.jsonl` in the run directory. Codes starting with `F` are faults and codes starting with `I` are normal events. The full list is in `src/events.rs`.

```
{"t_ns":255479604951750,"src":"coord","epoch":1,"code":"F140","name":"COORD_STALL","gap_us":84086}
```

## Running it

```sh
cargo test
cargo run -- campaign --out results --runs 30 --calibration-runs 12 --jobs 4
```

The campaign takes a little over three minutes. It exits with a non-zero status if any run fails or departs from the design, and keeps the logs of those runs under `runs/`.

## Limits

- Everything ran on one machine over loopback. Real networks and separate hosts would have different jitter, so the grace period has to be measured again there.
- macOS is not a real-time system, and none of these timings are guarantees.
- The supervisor is a single process. If it dies, the coordinator keeps working but nothing restarts it.
- Losing both checkpoint slots stops the job in safe mode. It does not recover on its own.
- Tasks must be safe to run more than once.
