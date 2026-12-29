from constants import HEARTBEAT_INTERVAL, MISSED_HEARTBEATS

class WorkerHealth:
    def __init__(self, now, grace_period):
        self.status = "alive"
        self.last_heard = now
        self.suspect_since = None
        self.grace_period = grace_period

    def heard(self, now):
        # returns True if the worker was suspected until now
        recovered = self.status == "suspect"
        self.status = "alive"
        self.last_heard = now
        return recovered

    def suspect(self, now):
        if self.status != "alive":
            return False
        self.status = "suspect"
        self.suspect_since = now
        return True

    def check(self, now):
        # returns the new status if it changed
        if self.status == "alive" and now - self.last_heard > MISSED_HEARTBEATS * HEARTBEAT_INTERVAL:
            self.suspect(now)
            return self.status
        if self.status == "suspect" and now - self.suspect_since > self.grace_period:
            self.status = "dead"
            return self.status
        return None

    def excuse(self, gap, now):
        # the server itself was stalled, so this silence says nothing about the worker
        self.last_heard = min(self.last_heard + gap, now)
        if self.status == "suspect":
            self.suspect_since = min(self.suspect_since + gap, now)
