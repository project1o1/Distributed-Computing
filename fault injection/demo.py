import argparse
import contextlib
import io
import os
import shutil
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from campaign import FAULTS, Run

DEFAULT_FAULTS = ["worker kill -9", "worker SIGSTOP (brief)", "corrupt checkpoint"]
GRACE_PERIOD = 0.09
SHOW_EVENTS = {
    "SERVER_SPAWN",
    "SERVER_READY",
    "WORKER_SUSPECT",
    "WORKER_DEAD",
    "LEASE_REVOKED",
    "SERVER_CRASH",
    "SERVER_HANG",
    "CHECKPOINT_INVALID",
    "RESULT_STALE",
    "RESULT_DUPLICATE",
    "SAFE_MODE",
    "JOB_DONE",
}


def format_token(token):
    return f"{token >> 32}:{token & 0xFFFFFFFF}"


def format_event(event):
    name = event["name"]
    if name == "SERVER_READY":
        return f"epoch={event['epoch']} jobs={event['jobs']}"
    if name == "SERVER_SPAWN":
        return f"pid={event['pid']}"
    if name == "SERVER_CRASH":
        return f"exit_code={event['exit_code']}"
    if name == "SERVER_HANG":
        return f"silent_ms={event['silent_ms']}"
    if name == "CHECKPOINT_INVALID":
        return f"path={event['path']}"
    if name in ("WORKER_SUSPECT", "WORKER_ALIVE"):
        return f"worker={event['worker_id']} reason={event['reason']}"
    if name == "WORKER_DEAD":
        return f"worker={event['worker_id']}"
    if name == "LEASE_REVOKED":
        return f"worker={event['worker_id']} token={format_token(event['token'])} reason={event['reason']}"
    if name == "LEASE_GRANT":
        return f"worker={event['worker_id']} token={format_token(event['token'])} frame={event['start_frame']}"
    if name in ("RESULT_STALE", "RESULT_DUPLICATE"):
        return f"token={format_token(event['token'])} frame={event['frame_num']}"
    if name == "JOB_DONE":
        return f"received={event['received']}"
    return ""


def print_trace(run):
    events = run.server_events.events
    if not events:
        return
    t0 = events[0]["t_ns"]
    saw_fault = False
    revoked_frame = None
    showed_post_recovery_grant = False
    for event in events:
        name = event["name"]
        if event.get("worker_id") == run.late_worker.ID and name in ("WORKER_SUSPECT", "WORKER_DEAD", "LEASE_REVOKED"):
            continue
        if name in ("WORKER_SUSPECT", "SERVER_CRASH", "SERVER_HANG", "CHECKPOINT_INVALID"):
            saw_fault = True
        if name == "LEASE_REVOKED" and event.get("worker_id") == run.target_id:
            grants = [e for e in events if e["name"] == "LEASE_GRANT" and e["token"] == event["token"]]
            if grants:
                revoked_frame = grants[0]["start_frame"]
        show = name in SHOW_EVENTS
        if name == "WORKER_ALIVE" and saw_fault and event.get("worker_id") == run.target_id:
            show = True
        if name == "LEASE_GRANT" and saw_fault and not showed_post_recovery_grant:
            if run.fault in ("server kill -9", "server SIGSTOP", "corrupt checkpoint"):
                if event["token"] >> 32 > 1:
                    show = True
                    showed_post_recovery_grant = True
            elif revoked_frame is not None and event.get("start_frame") == revoked_frame:
                show = True
                showed_post_recovery_grant = True
        if show:
            dt_ms = (event["t_ns"] - t0) / 1e6
            detail = format_event(event)
            print(f"  +{dt_ms:7.1f} ms  {name:<20} {detail}")


def run_demo(faults, seed):
    root = tempfile.mkdtemp(prefix="parallel-pilot-demo-")
    ok = True
    try:
        for i, fault in enumerate(faults):
            print(f"\n=== {fault} ===")
            folder = os.path.join(root, f"run-{i}")
            run = Run(folder, seed + i, fault, GRACE_PERIOD)
            with contextlib.redirect_stdout(io.StringIO()):
                result = run.execute()
            print_trace(run)
            passed = result["completed"] and not result["notes"]
            ok = ok and passed
            det = "n/a" if result["detection_ms"] is None else f"{result['detection_ms']:.1f} ms"
            rec = "n/a" if result["recovery_ms"] is None else f"{result['recovery_ms']:.1f} ms"
            status = "PASS" if passed else f"FAIL ({result['notes']})"
            print(
                f"  -> detect={det}  recover={rec}  dup={result['duplicates']}  "
                f"lost={result['lost']}  wrong={result['wrong']}  "
                f"fencing_violations={result['fencing_violations']}  "
                f"stale_rejected={result['stale']}  {status}"
            )
    finally:
        shutil.rmtree(root, ignore_errors=True)
    return ok


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description="Run single live fault-injection trials without modifying results/")
    parser.add_argument("faults", nargs="*", choices=FAULTS)
    parser.add_argument("--seed", type=int, default=42)
    args = parser.parse_args()
    sys.exit(0 if run_demo(args.faults or DEFAULT_FAULTS, args.seed) else 1)
