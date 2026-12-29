Heartbeat jitter over 4060 heartbeats: p50 0.08 ms, p99 8.38 ms, max 9.84 ms. Grace period: 89 ms.

| fault | detection p50 / p95 / max (ms) | recovery p50 / p95 / max (ms) | duplicates | lost | wrong | stale rejected | completed | as designed |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| no fault | n/a | n/a | 0 | 0 | 0 | 0 | 30/30 | 30/30 |
| worker kill -9 | 1.2 / 1.6 / 1.9 | 113.9 / 176.2 / 180.9 | 0 | 0 | 0 | 30 | 30/30 | 30/30 |
| worker SIGSTOP (brief) | 137.8 / 152.0 / 152.3 | 0.1 / 0.2 / 0.3 | 0 | 0 | 0 | 0 | 30/30 | 30/30 |
| worker SIGSTOP (long) | 137.7 / 151.6 / 154.2 | 251.4 / 294.7 / 304.3 | 0 | 0 | 0 | 7 | 30/30 | 30/30 |
| network silence | 140.2 / 149.6 / 149.8 | 253.7 / 292.9 / 322.7 | 0 | 0 | 0 | 1 | 30/30 | 30/30 |
| server kill -9 | 3.1 / 7.3 / 7.7 | 71.3 / 80.5 / 83.4 | 0 | 0 | 0 | 35 | 30/30 | 30/30 |
| server SIGSTOP | 238.6 / 251.6 / 253.5 | 311.8 / 327.0 / 327.4 | 0 | 0 | 0 | 33 | 30/30 | 30/30 |
| corrupt checkpoint | 52.8 / 58.1 / 58.6 | 71.1 / 78.4 / 81.3 | 0 | 0 | 0 | 38 | 30/30 | 30/30 |

29469 leases granted, 0 fencing violations.
