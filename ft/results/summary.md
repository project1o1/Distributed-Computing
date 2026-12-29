Heartbeat jitter over 2804 samples: p50 0.02 ms, p99 10.01 ms, max 16.34 ms. Grace period: 116 ms.

| fault | runs | detection p50 / p95 / max (ms) | recovery p50 / p95 / max (ms) | duplicates | lost | wrong values | stale results rejected | completed | as designed |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| no fault | 30 | n/a | n/a | 0 | 0 | 0 | 0 | 30/30 | 29/30 |
| worker kill -9 | 30 | 6.3 / 10.7 / 12.0 | 137.4 / 167.6 / 180.5 | 0 | 0 | 0 | 0 | 30/30 | 30/30 |
| worker SIGSTOP, brief | 30 | 133.1 / 147.8 / 152.9 | 3.3 / 6.8 / 7.9 | 0 | 0 | 0 | 0 | 30/30 | 30/30 |
| worker SIGSTOP, long | 30 | 131.2 / 152.7 / 153.4 | 266.6 / 295.1 / 301.5 | 0 | 0 | 0 | 30 | 30/30 | 30/30 |
| network silence | 30 | 132.0 / 154.4 / 157.0 | 270.9 / 305.4 / 308.0 | 0 | 0 | 0 | 28 | 30/30 | 29/30 |
| coordinator kill -9 | 30 | 6.6 / 12.9 / 14.2 | 78.4 / 105.9 / 116.4 | 0 | 0 | 0 | 99 | 30/30 | 29/30 |
| coordinator SIGSTOP | 30 | 249.0 / 257.8 / 259.1 | 334.2 / 364.5 / 364.9 | 0 | 0 | 0 | 105 | 30/30 | 29/30 |
| corrupt checkpoint | 30 | 28.7 / 38.2 / 39.0 | 80.7 / 110.0 / 116.6 | 0 | 0 | 0 | 120 | 30/30 | 29/30 |

Log replay over all runs: 29239 leases granted, 0 fencing violations.
